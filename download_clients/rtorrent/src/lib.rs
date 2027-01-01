use std::borrow::Cow;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use download_client_common::{name_refusal, torrent_info_hash};
use roxmltree::{Document, Node};
use scryer_plugin_pdk::payload::{Payload, PayloadBody, PayloadError};
use scryer_plugin_pdk::*;
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldOption, ConfigFieldRole, ConfigFieldType,
    DownloadClientCapabilities, DownloadClientDescriptor, DownloadControlAction, DownloadInputKind,
    DownloadIsolationMode, DownloadItemState, DownloadTorrentCapabilities, PluginCompletedDownload,
    PluginDescriptor, PluginDownloadClientAddRequest, PluginDownloadClientAddResponse,
    PluginDownloadClientControlRequest, PluginDownloadClientMarkImportedRequest,
    PluginDownloadClientStatus, PluginDownloadFeedbackScope, PluginDownloadItem,
    PluginDownloadOutputKind, PluginDownloadScopedListResponse, PluginErrorCode, PluginTorrentItem,
    ProviderDescriptor, SDK_VERSION,
};
use serde::{Deserialize, Serialize};

const IMPORTED_VIEW: &str = "scryer_imported";
const ROUTING_CATEGORY_CUSTOM_KEY: &str = "scryer.routing_category";
const SEED_CONFIG_VAR_PREFIX: &str = "rtorrent.seed_config.";

const UNUSABLE_TORRENT: &str = "Scryer sent torrent bytes rTorrent could not accept.";

#[derive(Debug, Clone)]
struct RTorrentConfig {
    rpc_url: String,
    username: String,
    password: String,
    category: String,
    post_import_category: String,
    directory: String,
    recent_priority: i64,
    older_priority: i64,
    add_stopped: bool,
}

#[derive(Debug, Clone, Default)]
struct RTorrentTorrent {
    name: String,
    hash: String,
    path: String,
    category: String,
    routing_category: String,
    total_size: i64,
    remaining_size: i64,
    down_rate: i64,
    ratio: i64,
    is_active: bool,
    is_finished: bool,
    finished_time: i64,
    /// `d.is_private=`; `None` when the rTorrent build did not return the column.
    is_private: Option<bool>,
}

impl RTorrentTorrent {
    /// Keep feedback bound to the routing category after `d.custom1` is changed on import.
    fn feedback_category(&self) -> &str {
        if self.routing_category.trim().is_empty() {
            &self.category
        } else {
            &self.routing_category
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
struct RTorrentSeedConfig {
    ratio: Option<f64>,
    seed_time_seconds: Option<i64>,
}

#[derive(Debug, Clone)]
enum XmlValue {
    String(String),
    /// The torrent of the add, as base64.
    Torrent,
}

/// A failure the bridge delivers with its own code instead of `Temporary`.
fn rtorrent_error(code: impl Into<PluginErrorCode>, public_message: &str) -> Error {
    plugin_error(code, public_message).into_error()
}

fn build_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: "rtorrent".to_string(),
        name: "rTorrent".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::DownloadClient(DownloadClientDescriptor {
            provider_type: "rtorrent".to_string(),
            provider_aliases: vec!["rTorrent".to_string()],
            config_fields: config_fields(),
            default_base_url: None,
            allowed_hosts: vec![],
            accepted_inputs: vec![
                DownloadInputKind::MagnetUri,
                DownloadInputKind::TorrentUrl,
                DownloadInputKind::TorrentBytes,
                DownloadInputKind::TorrentFile,
            ],
            isolation_modes: vec![DownloadIsolationMode::Tag, DownloadIsolationMode::Directory],
            capabilities: DownloadClientCapabilities {
                category_scoped_feedback: true,
                pause: false,
                resume: false,
                remove: true,
                remove_with_data: false,
                mark_imported: true,
                mark_imported_non_destructive: true,
                prepare_for_import: false,
                client_status: true,
                queue_priority: true,
                seed_limits: true,
                start_paused: true,
                force_start: false,
                per_download_directory: true,
                host_fs_required: false,
                test_connection: true,
                // rTorrent only fetches torrents.
                http: None,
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
                        DownloadIsolationMode::Tag,
                        DownloadIsolationMode::Directory,
                    ],
                    post_import_isolation_modes: vec![DownloadIsolationMode::Tag],
                    supports_seed_ratio_limit: true,
                    supports_seed_time_limit: true,
                    supports_start_paused: true,
                    supports_force_start: false,
                    supports_sequential_download: false,
                    supports_first_last_piece_priority: false,
                    supports_content_layout: false,
                    supports_skip_checking: false,
                    supports_auto_management: false,
                    supports_post_import_isolation: true,
                    reports_content_paths: true,
                    ..DownloadTorrentCapabilities::default()
                }),
                ..DownloadClientCapabilities::default()
            },
        }),
    }
}

fn scoped_response<T>(items: Vec<T>) -> PluginDownloadScopedListResponse<T> {
    PluginDownloadScopedListResponse {
        items,
        failures: Vec::new(),
    }
}

fn add(
    mut request: PluginDownloadClientAddRequest,
) -> Result<PluginDownloadClientAddResponse, Error> {
    let config = RTorrentConfig::from_config()?;
    let category = request
        .routing
        .isolation_value
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| config.category.clone());
    let directory = request
        .routing
        .download_directory
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| config.directory.clone());
    let priority = if request.release.is_recent.unwrap_or(false) {
        config.recent_priority
    } else {
        config.older_priority
    };
    let mut args = vec![XmlValue::String(String::new())];
    let hash;
    let torrent = Payload::take(&mut request)
        .or_plugin_error(PluginErrorCode::Permanent, UNUSABLE_TORRENT)?;
    let method = if let Some(torrent) = &torrent {
        hash = derive_info_hash(&request, Some(torrent))
            .or_plugin_error(PluginErrorCode::Permanent, UNUSABLE_TORRENT)?;
        args.push(XmlValue::Torrent);
        if config.add_stopped {
            "load.raw"
        } else {
            "load.raw_start"
        }
    } else if let Some(source) = source_url(&request) {
        hash = derive_info_hash(&request, None)
            .or_plugin_error(PluginErrorCode::Permanent, UNUSABLE_TORRENT)?;
        args.push(XmlValue::String(source));
        if config.add_stopped {
            "load.normal"
        } else {
            "load.start"
        }
    } else {
        return plugin_error(PluginErrorCode::Permanent, "download source is missing").err();
    };
    args.extend(
        command_list(&category, priority, &directory)?
            .into_iter()
            .map(XmlValue::String),
    );
    let response = call_with_torrent(&config, method, args, torrent.as_ref())?;
    if int_response(&response)? != 0 {
        return Err(rtorrent_error(
            codes::DOWNLOAD_REJECTED,
            "rTorrent did not accept the torrent",
        ));
    }
    // rTorrent has already taken the torrent by this point, so refusing here
    // would leave the daemon downloading something Scryer has no handle on.
    // Fall back to the magnet's btih and then to the torrent itself before
    // giving up.
    let hash = hash.ok_or_else(|| {
        rtorrent_error(
            PluginErrorCode::Temporary,
            "rTorrent add could not determine the torrent's info hash",
        )
    })?;
    store_seed_config(&hash, &request)?;
    Ok(PluginDownloadClientAddResponse {
        client_item_id: hash.clone(),
        info_hash: Some(hash),
    })
}

fn list_queue(
    scope: Option<&PluginDownloadFeedbackScope>,
) -> Result<Vec<PluginDownloadItem>, Error> {
    let config = RTorrentConfig::from_config()?;
    Ok(feedback_torrents(&config, scope)?
        .into_iter()
        .map(torrent_to_item)
        .collect())
}

fn list_history() -> Result<Vec<PluginDownloadItem>, Error> {
    let config = RTorrentConfig::from_config()?;
    let mut torrents = feedback_torrents(&config, None)?;
    sort_torrents_by_completion(&mut torrents);
    Ok(torrents.into_iter().map(torrent_to_item).collect())
}

/// The newest completions first, at most `limit` of them.
fn list_completed(
    scope: Option<&PluginDownloadFeedbackScope>,
    limit: Option<usize>,
) -> Result<Vec<PluginCompletedDownload>, Error> {
    let config = RTorrentConfig::from_config()?;
    Ok(completed_feedback_torrents(&config, scope)?
        .into_iter()
        .take(limit.unwrap_or(usize::MAX))
        .map(torrent_to_completed)
        .collect())
}

fn control(request: PluginDownloadClientControlRequest) -> Result<(), Error> {
    let config = RTorrentConfig::from_config()?;
    match request.action {
        DownloadControlAction::Remove => {
            if request.remove_data {
                return plugin_error(
                    PluginErrorCode::Unsupported,
                    "Scryer deletes rTorrent data through host filesystem access; this ABI only supports d.erase",
                )
                .err();
            }
            let response = call_document(
                &config,
                "d.erase",
                vec![XmlValue::String(normalize_hash(&request.client_item_id))],
            )?;
            if int_response(&response)? != 0 {
                return Err(rtorrent_error(
                    PluginErrorCode::Temporary,
                    "rTorrent did not remove the torrent",
                ));
            }
        }
        DownloadControlAction::Pause
        | DownloadControlAction::Resume
        | DownloadControlAction::ForceStart => {
            return plugin_error(
                PluginErrorCode::Unsupported,
                "rTorrent control action is not implemented by Scryer's rTorrent client",
            )
            .err();
        }
    }
    Ok(())
}

fn mark_imported(request: PluginDownloadClientMarkImportedRequest) -> Result<(), Error> {
    let config = RTorrentConfig::from_config()?;
    let hash = normalize_hash(
        &request
            .info_hash
            .clone()
            .unwrap_or_else(|| request.client_item_id.clone()),
    );
    if !config.post_import_category.is_empty() && config.post_import_category != config.category {
        let response = call_document(&config, "d.custom1", vec![XmlValue::String(hash.clone())])?;
        let routing_category = decode_category(&string_response(&response)?);
        if !routing_category.trim().is_empty()
            && !routing_category.eq_ignore_ascii_case(&config.post_import_category)
        {
            let response = call_document(
                &config,
                "d.custom.set",
                vec![
                    XmlValue::String(hash.clone()),
                    XmlValue::String(ROUTING_CATEGORY_CUSTOM_KEY.to_string()),
                    XmlValue::String(routing_category),
                ],
            )?;
            if int_response(&response)? != 0 {
                return Err(rtorrent_error(
                    PluginErrorCode::Temporary,
                    "rTorrent did not preserve the routing category before moving the imported torrent",
                ));
            }
        }
        let response = call_document(
            &config,
            "d.custom1.set",
            vec![
                XmlValue::String(hash.clone()),
                XmlValue::String(config.post_import_category.clone()),
            ],
        )?;
        if int_response(&response)? != 0 {
            return Err(rtorrent_error(
                PluginErrorCode::Temporary,
                "rTorrent did not update the imported torrent category",
            ));
        }
    }
    let response = call_document(
        &config,
        "d.views.push_back_unique",
        vec![
            XmlValue::String(hash),
            XmlValue::String(IMPORTED_VIEW.to_string()),
        ],
    )?;
    if int_response(&response)? != 0 {
        return Err(rtorrent_error(
            PluginErrorCode::Temporary,
            "rTorrent did not add the imported torrent to the imported view",
        ));
    }
    Ok(())
}

fn status() -> Result<PluginDownloadClientStatus, Error> {
    let config = RTorrentConfig::from_config()?;
    let version = get_version(&config)?;
    Ok(PluginDownloadClientStatus {
            version: Some(version),
            is_localhost: Some(is_localhost_url(&config.rpc_url)),
            remote_output_roots: if config.directory.is_empty() {
                Vec::new()
            } else {
                vec![config.directory]
            },
            // Moving an imported torrent into another category retains it in rTorrent. Reporting
            // otherwise prevents the host from calling `mark_imported` to perform that move.
            removes_completed_downloads: Some(false),
            sorting_mode: Some("rtorrent-xmlrpc".to_string()),
            warnings: vec![
                "Remove with data is unavailable because Scryer's rTorrent implementation deletes files through the host filesystem".to_string(),
                format!("Imported torrents are also pushed into the {IMPORTED_VIEW} view"),
            ],
    })
}

fn test_connection() -> Result<String, Error> {
    let config = RTorrentConfig::from_config()?;
    let version = get_version(&config)?;
    if version_lt(&version, "0.9.0") {
        return plugin_error(
            PluginErrorCode::Permanent,
            format!("rTorrent {version} is older than Scryer's required 0.9.0"),
        )
        .err();
    }
    let _ = list_torrents(&config)?;
    Ok(version)
}

impl RTorrentConfig {
    fn from_config() -> Result<Self, Error> {
        let host = config_value("host").unwrap_or_else(|| "localhost".to_string());
        let port = config_value("port").unwrap_or_else(|| "8080".to_string());
        let url_base = config_value("url_base").unwrap_or_else(|| "RPC2".to_string());
        let scheme = if config_bool("use_ssl", false) {
            "https"
        } else {
            "http"
        };
        Ok(Self {
            rpc_url: format!(
                "{scheme}://{host}:{port}/{}",
                url_base.trim_start_matches('/')
            ),
            username: config_value("username").unwrap_or_default(),
            password: config_value("password").unwrap_or_default(),
            category: config_text_or("category", "scryer-tv"),
            post_import_category: config_value("post_import_category").unwrap_or_default(),
            directory: config_value("directory").unwrap_or_default(),
            recent_priority: config_value("recent_priority")
                .and_then(|value| value.parse().ok())
                .unwrap_or(2),
            older_priority: config_value("older_priority")
                .and_then(|value| value.parse().ok())
                .unwrap_or(2),
            add_stopped: config_bool("add_stopped", false),
        })
    }
}

fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        field(
            "host",
            "Host",
            ConfigFieldType::String,
            true,
            Some("localhost"),
            None,
        ),
        field(
            "port",
            "Port",
            ConfigFieldType::Number,
            true,
            Some("8080"),
            None,
        ),
        field(
            "use_ssl",
            "Use SSL",
            ConfigFieldType::Bool,
            false,
            Some("false"),
            None,
        ),
        connection_field("url_base", "URL Path", true, Some("RPC2"), None),
        field(
            "username",
            "Username",
            ConfigFieldType::String,
            false,
            None,
            None,
        ),
        field(
            "password",
            "Password",
            ConfigFieldType::Password,
            false,
            None,
            None,
        ),
        field(
            "category",
            "Category",
            ConfigFieldType::String,
            true,
            Some("scryer-tv"),
            None,
        ),
        field(
            "post_import_category",
            "Post Import Category",
            ConfigFieldType::String,
            false,
            None,
            None,
        ),
        field(
            "directory",
            "Directory",
            ConfigFieldType::Path,
            false,
            None,
            None,
        ),
        priority_field("recent_priority", "Recent Priority"),
        priority_field("older_priority", "Older Priority"),
        field(
            "add_stopped",
            "Add Stopped",
            ConfigFieldType::Bool,
            false,
            Some("false"),
            None,
        ),
    ]
}

fn priority_field(key: &str, label: &str) -> ConfigFieldDef {
    ConfigFieldDef {
        key: key.to_string(),
        label: label.to_string(),
        field_type: ConfigFieldType::Select,
        required: false,
        default_value: Some("2".to_string()),
        value_source: Default::default(),
        host_binding: None,
        role: None,
        options: vec![
            ConfigFieldOption {
                value: "0".to_string(),
                label: "Very Low".to_string(),
                config_overrides: Default::default(),
            },
            ConfigFieldOption {
                value: "1".to_string(),
                label: "Low".to_string(),
                config_overrides: Default::default(),
            },
            ConfigFieldOption {
                value: "2".to_string(),
                label: "Normal".to_string(),
                config_overrides: Default::default(),
            },
            ConfigFieldOption {
                value: "3".to_string(),
                label: "High".to_string(),
                config_overrides: Default::default(),
            },
        ],
        help_text: None,
        ..Default::default()
    }
}

fn get_version(config: &RTorrentConfig) -> Result<String, Error> {
    let response = call_document(config, "system.client_version", vec![])?;
    Ok(string_response(&response)?.if_empty("0.0.0"))
}

fn list_torrents(config: &RTorrentConfig) -> Result<Vec<RTorrentTorrent>, Error> {
    let response = call_document(
        config,
        "d.multicall2",
        vec![
            XmlValue::String(String::new()),
            XmlValue::String(String::new()),
            XmlValue::String("d.name=".to_string()),
            XmlValue::String("d.hash=".to_string()),
            XmlValue::String("d.base_path=".to_string()),
            XmlValue::String("d.custom1=".to_string()),
            XmlValue::String(format!("d.custom={ROUTING_CATEGORY_CUSTOM_KEY}")),
            XmlValue::String("d.size_bytes=".to_string()),
            XmlValue::String("d.left_bytes=".to_string()),
            XmlValue::String("d.down.rate=".to_string()),
            XmlValue::String("d.ratio=".to_string()),
            XmlValue::String("d.is_open=".to_string()),
            XmlValue::String("d.is_active=".to_string()),
            XmlValue::String("d.complete=".to_string()),
            XmlValue::String("d.timestamp.finished=".to_string()),
            // Appended last so older rTorrent builds that omit it keep parsing.
            XmlValue::String("d.is_private=".to_string()),
        ],
    )?;
    parse_torrents(&response)
}

fn call_document(
    config: &RTorrentConfig,
    method: &str,
    params: Vec<XmlValue>,
) -> Result<String, Error> {
    call_with_torrent(config, method, params, None)
}

/// [`call_document`] for a call whose [`XmlValue::Torrent`] is `torrent`.
fn call_with_torrent(
    config: &RTorrentConfig,
    method: &str,
    params: Vec<XmlValue>,
    torrent: Option<&Payload>,
) -> Result<String, Error> {
    let body = xml_call(method, &params);
    let mut request = HttpRequest::new(&config.rpc_url)
        .with_method("POST")
        .with_header("Content-Type", "text/xml")
        .with_header("User-Agent", "scryer-rtorrent-plugin/0.1");
    if !config.username.is_empty() || !config.password.is_empty() {
        let auth = STANDARD.encode(format!("{}:{}", config.username, config.password));
        request = request.with_header("Authorization", format!("Basic {auth}"));
    }
    let response = body.send(&request, torrent).map_err(|error| {
        name_refusal(
            error,
            "Scryer could not send the request to rTorrent; the file may be too large.",
        )
        .context("rTorrent XML-RPC request failed")
    })?;
    let status = response.status_code();
    let retry_after = response
        .headers()
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("retry-after"))
        .map(|(_, value)| value.clone());
    let text = String::from_utf8(response.into_body())
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    if status >= 300 {
        return Err(http_failure(config, status, retry_after.as_deref(), &text));
    }
    check_fault(method, &text)?;
    Ok(text)
}

/// The XML-RPC endpoint sits behind a web server (SCGI mount or a ruTorrent
/// `RPC2`), so its HTTP status is about that server: a 401 there is the
/// configured basic-auth username and password being refused.
fn http_failure(
    config: &RTorrentConfig,
    status: u16,
    retry_after: Option<&str>,
    body: &str,
) -> Error {
    let debug = format!("rTorrent XML-RPC returned HTTP {status}: {body}");
    let error = match status {
        401 | 403 if !config.username.is_empty() || !config.password.is_empty() => plugin_error(
            codes::INVALID_USERNAME_PASSWORD,
            "rTorrent rejected the configured username or password.",
        ),
        401 | 403 => plugin_error(
            PluginErrorCode::AuthFailed,
            "rTorrent's XML-RPC endpoint requires credentials.",
        ),
        300..=399 | 404 => plugin_error(
            codes::ENDPOINT_NOT_FOUND,
            "No rTorrent XML-RPC endpoint was found at this address; check the URL path.",
        ),
        _ => {
            return match check_http_status(status, retry_after) {
                Err(error) => error.context(debug),
                Ok(()) => plugin_error(
                    PluginErrorCode::Temporary,
                    "rTorrent returned an unexpected HTTP status.",
                )
                .debug(debug)
                .into_error(),
            };
        }
    };
    error.debug(debug).into_error()
}

fn parse_xml(xml: &str) -> Result<Document<'_>, Error> {
    Document::parse(xml).map_err(|error| {
        let code = if xml.trim_start().starts_with("<!") || xml.contains("<html") {
            codes::ENDPOINT_NOT_FOUND
        } else {
            codes::INVALID_RESPONSE
        };
        plugin_error(code, "rTorrent returned a response Scryer could not read.")
            .debug(format!("invalid XML: {error}"))
            .into_error()
    })
}

fn parse_torrents(xml: &str) -> Result<Vec<RTorrentTorrent>, Error> {
    let doc = parse_xml(xml)?;
    let response_value = first_response_value(&doc).ok_or_else(|| {
        rtorrent_error(
            codes::INVALID_RESPONSE,
            "rTorrent response missing torrent array",
        )
    })?;
    let mut out = Vec::new();
    for row in array_values(response_value) {
        let values = array_values(row);
        if values.len() < 13 {
            continue;
        }
        out.push(RTorrentTorrent {
            name: node_text(values[0]).unwrap_or_default(),
            hash: normalize_hash(&node_text(values[1]).unwrap_or_default()),
            path: node_text(values[2]).unwrap_or_default(),
            category: decode_category(&node_text(values[3]).unwrap_or_default()),
            routing_category: decode_category(&node_text(values[4]).unwrap_or_default()),
            total_size: parse_i64(values[5]),
            remaining_size: parse_i64(values[6]),
            down_rate: parse_i64(values[7]),
            ratio: parse_i64(values[8]),
            is_active: parse_i64(values[10]) != 0,
            is_finished: parse_i64(values[11]) != 0,
            finished_time: parse_i64(values[12]),
            is_private: values.get(13).map(|value| parse_i64(*value) != 0),
        });
    }
    Ok(out)
}

fn torrent_to_item(torrent: RTorrentTorrent) -> PluginDownloadItem {
    let state = if torrent.is_finished {
        DownloadItemState::Completed
    } else if torrent.is_active {
        DownloadItemState::Downloading
    } else {
        DownloadItemState::Paused
    };
    let eta = if torrent.down_rate > 0 {
        Some(torrent.remaining_size / torrent.down_rate)
    } else {
        Some(0)
    };
    let now = now_unix_seconds();
    let can_remove = derive_can_remove(&torrent, now);
    PluginDownloadItem {
        client_item_id: torrent.hash.clone(),
        download_id: None,
        info_hash: Some(torrent.hash.clone()),
        title: torrent.name.clone(),
        state,
        message: None,
        category: non_empty(torrent.category.clone()),
        remote_output_path: non_empty(torrent.path.clone()),
        torrent: Some(PluginTorrentItem {
            info_hash_v1: Some(torrent.hash.clone()),
            tags: non_empty(torrent.category.clone()).into_iter().collect(),
            save_path: non_empty(torrent.path.clone()),
            content_paths: non_empty(torrent.path.clone()).into_iter().collect(),
            download_rate_bytes_per_second: Some(torrent.down_rate),
            seed_ratio: Some(torrent.ratio as f64 / 1000.0),
            seed_time_seconds: seed_time_seconds(&torrent, now),
            is_private: torrent.is_private,
            raw_status: Some(format!(
                "active={},finished={}",
                torrent.is_active, torrent.is_finished
            )),
            ..PluginTorrentItem::default()
        }),
        total_size_bytes: Some(torrent.total_size),
        remaining_size_bytes: Some(torrent.remaining_size),
        eta_seconds: eta,
        progress_percent: if torrent.total_size > 0 {
            Some(
                (((torrent.total_size - torrent.remaining_size) as f64 / torrent.total_size as f64)
                    * 100.0)
                    .round()
                    .clamp(0.0, 100.0) as u8,
            )
        } else {
            None
        },
        // Data completeness only; whether a move is safe while seeding is decided Scryer-side.
        can_move_files: Some(torrent.is_finished),
        can_remove,
        removed: Some(false),
        raw_state: Some(format!(
            "active={},finished={}",
            torrent.is_active, torrent.is_finished
        )),
        completed_at: (torrent.finished_time > 0).then(|| torrent.finished_time.to_string()),
        // rTorrent keeps no add time: `d.timestamp.started` is when the
        // torrent was last started and `d.creation_date` is the metainfo's own.
        added_at: None,
        http: None,
    }
}

fn feedback_scope_allows(scope: &PluginDownloadFeedbackScope, actual: &str) -> bool {
    let actual = actual.trim();
    let configured = scope
        .categories
        .iter()
        .map(|category| category.trim())
        .filter(|category| !category.is_empty())
        .collect::<Vec<_>>();
    configured.is_empty()
        || configured
            .into_iter()
            .any(|category| category.eq_ignore_ascii_case(actual))
}

fn feedback_torrents(
    config: &RTorrentConfig,
    scope: Option<&PluginDownloadFeedbackScope>,
) -> Result<Vec<RTorrentTorrent>, Error> {
    Ok(list_torrents(config)?
        .into_iter()
        .filter(|torrent| torrent_matches_feedback_scope(config, scope, torrent))
        .collect())
}

/// A per-scope listing admits the post-import label the same way the unscoped one does.
///
/// Without the routing stash the original scope is unknowable, so the relabelled torrent is
/// offered to every scope rather than to none: the host dedupes by hash and owns "already
/// imported", while a scope that stops naming the torrent would end its binding. A torrent whose
/// stash survived still resolves to its original category and is scoped normally.
fn torrent_matches_feedback_scope(
    config: &RTorrentConfig,
    scope: Option<&PluginDownloadFeedbackScope>,
    torrent: &RTorrentTorrent,
) -> bool {
    torrent_matches_scope(config, torrent)
        && scope.is_none_or(|scope| {
            feedback_scope_allows(scope, torrent.feedback_category())
                || is_post_import_label(config, torrent)
        })
}

fn sort_torrents_by_completion(torrents: &mut [RTorrentTorrent]) {
    torrents.sort_by(|left, right| {
        right
            .finished_time
            .cmp(&left.finished_time)
            .then_with(|| left.hash.cmp(&right.hash))
    });
}

fn completed_feedback_torrents(
    config: &RTorrentConfig,
    scope: Option<&PluginDownloadFeedbackScope>,
) -> Result<Vec<RTorrentTorrent>, Error> {
    let mut torrents = feedback_torrents(config, scope)?
        .into_iter()
        .filter(|torrent| torrent.is_finished)
        .collect::<Vec<_>>();
    sort_torrents_by_completion(&mut torrents);
    Ok(torrents)
}

fn torrent_matches_scope(config: &RTorrentConfig, torrent: &RTorrentTorrent) -> bool {
    (category_allowed(&config.category, torrent.feedback_category())
        || is_post_import_label(config, torrent))
        && !torrent.path.trim().is_empty()
        && !torrent.path.trim_start().starts_with('.')
}

/// The post-import label is a marker, never a reason to drop a torrent from a listing.
///
/// `mark_imported` relabels `d.custom1` to the configured post-import category
/// and pushes the torrent into the `scryer_imported` view. `feedback_category` normally papers
/// over the relabel because the pre-import routing category was stashed in
/// `d.custom.scryer.routing_category` at add time — but when that stash is missing (a torrent
/// added before the stash existed, or added outside Scryer and adopted later) the only category
/// left after import is the post-import label, which the configured allowlist rejects. The
/// torrent then disappeared from every listing entry point while rTorrent still held it, and
/// Scryer's tracker — which treats the listing as authoritative — ended its binding on the next
/// tick. Recognising the post-import label keeps those torrents listed. The configured routing
/// allowlist itself is untouched.
fn is_post_import_label(config: &RTorrentConfig, torrent: &RTorrentTorrent) -> bool {
    let post_import = config.post_import_category.trim();
    !post_import.is_empty() && post_import.eq_ignore_ascii_case(torrent.feedback_category().trim())
}

/// `category` may list several labels, comma or newline separated.
///
/// The host tags each download with its per-scope routing category, so a single
/// client can legitimately hold `movies`, `tv` and `anime` at once. Matching the
/// queue against one configured value made every other facet's downloads
/// invisible: they were never listed, never tracked, and so never imported,
/// while `add` had happily tagged them. An empty setting still
/// matches everything, and a single value behaves exactly as before.
fn category_allowed(configured: &str, actual: &str) -> bool {
    let actual = actual.trim();
    let mut configured_any = false;
    for want in configured.split([',', '\n']) {
        let want = want.trim();
        if want.is_empty() {
            continue;
        }
        configured_any = true;
        if want.eq_ignore_ascii_case(actual) {
            return true;
        }
    }
    !configured_any
}

fn torrent_to_completed(torrent: RTorrentTorrent) -> PluginCompletedDownload {
    PluginCompletedDownload {
        client_item_id: torrent.hash.clone(),
        download_id: None,
        info_hash: Some(torrent.hash),
        name: torrent.name,
        release_name: None,
        dest_dir: torrent.path.clone(),
        category: non_empty(torrent.category),
        output_kind: Some(if path_looks_like_file(&torrent.path) {
            PluginDownloadOutputKind::File
        } else {
            PluginDownloadOutputKind::Directory
        }),
        content_paths: non_empty(torrent.path).into_iter().collect(),
        size_bytes: Some(torrent.total_size),
        completed_at: (torrent.finished_time > 0).then(|| torrent.finished_time.to_string()),
        parameters: Vec::new(),
        subtitle_paths: Vec::new(),
    }
}

/// Honest `can_remove` for rTorrent.
///
/// rTorrent exposes no per-torrent seeding limit, so the only goal this plugin can measure is
/// the one Scryer handed it at add time (stashed in a plugin variable). When that stash is
/// missing — a fresh plugin instance, or a torrent added outside Scryer — the plugin cannot
/// know whether seeding is finished and reports `None` so Scryer-side evaluation decides.
fn derive_can_remove(torrent: &RTorrentTorrent, now: i64) -> Option<bool> {
    derive_can_remove_with_config(torrent, seed_config(&torrent.hash), now)
}

fn derive_can_remove_with_config(
    torrent: &RTorrentTorrent,
    seed_config: Option<RTorrentSeedConfig>,
    now: i64,
) -> Option<bool> {
    if !torrent.is_finished {
        return Some(false);
    }

    let seed_config = seed_config?;

    let ratio = torrent.ratio as f64 / 1000.0;
    if seed_config.ratio.is_some_and(|limit| ratio >= limit) {
        return Some(true);
    }

    if let Some(seed_time_seconds) = seed_config.seed_time_seconds
        && torrent.finished_time > 0
    {
        return Some(now.saturating_sub(torrent.finished_time) >= seed_time_seconds);
    }

    // A ratio goal exists but is not met yet; a seed-time goal without a finished timestamp
    // is unmeasurable, so only the ratio verdict is reportable.
    if seed_config.ratio.is_some() {
        Some(false)
    } else {
        None
    }
}

/// Seconds the torrent has been seeding, derived from rTorrent's finished timestamp.
fn seed_time_seconds(torrent: &RTorrentTorrent, now: i64) -> Option<i64> {
    (torrent.is_finished && torrent.finished_time > 0)
        .then(|| now.saturating_sub(torrent.finished_time).max(0))
}

fn store_seed_config(hash: &str, request: &PluginDownloadClientAddRequest) -> Result<(), Error> {
    let seed_config = RTorrentSeedConfig {
        ratio: request
            .torrent
            .as_ref()
            .and_then(|torrent| torrent.seed_goal_ratio)
            .or(request.release.seed_goal_ratio),
        seed_time_seconds: request
            .torrent
            .as_ref()
            .and_then(|torrent| torrent.seed_goal_seconds)
            .or(request.release.seed_goal_seconds),
    };

    if seed_config.ratio.is_some() || seed_config.seed_time_seconds.is_some() {
        var::set(seed_config_var_key(hash), json::to_string(&seed_config)?)?;
    }

    Ok(())
}

fn seed_config(hash: &str) -> Option<RTorrentSeedConfig> {
    let key = seed_config_var_key(hash);
    var::get::<String>(&key)
        .ok()
        .flatten()
        .and_then(|raw| json::from_str(&raw).ok())
}

fn seed_config_var_key(hash: &str) -> String {
    format!("{SEED_CONFIG_VAR_PREFIX}{}", normalize_hash(hash))
}

fn now_unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// `value` as one argument of a command rTorrent parses out of a string, or
/// none when its grammar cannot express the value (rTorrent's `rpc/parse.cc`
/// and `rpc/parse_commands.cc`).
///
/// Unquoted, an argument ends at whitespace, `,` or `;`, and what follows a `;`
/// is the next command; `\` escapes, and a leading `{` or `(` opens a list or a
/// call. Between quotes only `"` and `\` mean anything, and `\` escapes both.
/// Quotes do not help a leading `$`, which makes rTorrent run the parsed string
/// as a command. Control characters name no label or folder and are refused.
fn command_argument(value: &str) -> Option<Cow<'_, str>> {
    // rTorrent drops the blanks around an unquoted argument.
    let bare = value.trim_matches([' ', '\t']);
    if bare.starts_with('$') || bare.contains(char::is_control) {
        return None;
    }
    if !bare.starts_with(['{', '(']) && !bare.contains([' ', ',', ';', '"', '\\']) {
        return Some(Cow::Borrowed(value));
    }
    let escaped = bare.replace('\\', r"\\").replace('"', r#"\""#);
    Some(Cow::Owned(format!("\"{escaped}\"")))
}

fn command_list(label: &str, priority: i64, directory: &str) -> Result<Vec<String>, Error> {
    let mut commands = Vec::new();
    if !label.trim().is_empty() {
        let Some(label) = command_argument(label) else {
            return plugin_error(
                PluginErrorCode::Permanent,
                "rTorrent cannot take the category: it starts with '$' or holds a control character",
            )
            .err();
        };
        commands.push(format!("d.custom1.set={label}"));
        commands.push(format!(
            "d.custom.set={ROUTING_CATEGORY_CUSTOM_KEY},{label}"
        ));
    }
    if priority != 2 {
        commands.push(format!("d.priority.set={priority}"));
    }
    if !directory.trim().is_empty() {
        let Some(directory) = command_argument(directory) else {
            return plugin_error(
                PluginErrorCode::Permanent,
                "rTorrent cannot take the directory: it starts with '$' or holds a control character",
            )
            .err();
        };
        commands.push(format!("d.directory.set={directory}"));
    }
    Ok(commands)
}

fn int_response(xml: &str) -> Result<i64, Error> {
    let doc = parse_xml(xml)?;
    Ok(first_response_value(&doc)
        .map(parse_i64)
        .unwrap_or_default())
}

fn string_response(xml: &str) -> Result<String, Error> {
    let doc = parse_xml(xml)?;
    Ok(first_response_value(&doc)
        .and_then(node_text)
        .unwrap_or_default())
}

fn check_fault(method: &str, xml: &str) -> Result<(), Error> {
    if !xml.contains("<fault>") {
        return Ok(());
    }
    let doc = parse_xml(xml)?;
    let fault = doc
        .descendants()
        .find(|node| node.has_tag_name("fault"))
        .ok_or_else(|| {
            rtorrent_error(
                codes::INVALID_RESPONSE,
                "rTorrent returned an XML-RPC fault",
            )
        })?;
    let code = member_value(fault, "faultCode")
        .and_then(node_text)
        .unwrap_or_default();
    let message = member_value(fault, "faultString")
        .and_then(node_text)
        .unwrap_or_default();
    Err(fault_error(method, &code, &message))
}

/// rTorrent's fault text is its own wording and goes to the debug detail; the
/// code is read from the faults whose cause is unambiguous.
fn fault_error(method: &str, code: &str, message: &str) -> Error {
    let lowered = message.to_ascii_lowercase();
    let error = if lowered.contains("could not find info-hash") {
        plugin_error(
            codes::ITEM_NOT_FOUND,
            "rTorrent no longer has that torrent.",
        )
    } else if lowered.contains("permission denied") || lowered.contains("read-only") {
        plugin_error(
            codes::PATH_NOT_WRITABLE,
            "rTorrent cannot write to the download directory.",
        )
    } else if method.starts_with("load.") {
        plugin_error(
            codes::DOWNLOAD_REJECTED,
            "rTorrent refused to add the torrent.",
        )
    } else {
        plugin_error(
            PluginErrorCode::Temporary,
            "rTorrent returned an XML-RPC fault.",
        )
    };
    error
        .debug(format!("rTorrent returned error code {code}: {message}"))
        .into_error()
}

fn first_response_value<'a>(doc: &'a Document<'a>) -> Option<Node<'a, 'a>> {
    doc.descendants()
        .find(|node| node.has_tag_name("param"))?
        .children()
        .find(|node| node.has_tag_name("value"))
}

fn array_values<'a>(node: Node<'a, 'a>) -> Vec<Node<'a, 'a>> {
    node.children()
        .find(|child| child.has_tag_name("array"))
        .and_then(|array| array.children().find(|child| child.has_tag_name("data")))
        .map(|data| {
            data.children()
                .filter(|child| child.has_tag_name("value"))
                .collect()
        })
        .unwrap_or_default()
}

fn member_value<'a>(node: Node<'a, 'a>, name: &str) -> Option<Node<'a, 'a>> {
    node.descendants()
        .filter(|child| child.has_tag_name("member"))
        .find(|member| {
            member
                .children()
                .find(|child| child.has_tag_name("name"))
                .and_then(|child| child.text())
                == Some(name)
        })?
        .children()
        .find(|child| child.has_tag_name("value"))
}

fn node_text(node: Node<'_, '_>) -> Option<String> {
    node.descendants()
        .find(|child| child.is_text() || child.text().is_some())
        .and_then(|child| child.text())
        .map(str::to_string)
}

fn parse_i64(node: Node<'_, '_>) -> i64 {
    node_text(node)
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or_default()
}

/// The body of an XML-RPC call.
fn xml_call(method: &str, params: &[XmlValue]) -> PayloadBody {
    let mut body = PayloadBody::new();
    let mut xml = format!(
        "<?xml version=\"1.0\"?><methodCall><methodName>{}</methodName><params>",
        xml_escape(method)
    );
    for param in params {
        xml.push_str("<param><value>");
        match param {
            XmlValue::String(value) => {
                xml.push_str("<string>");
                xml.push_str(&xml_escape(value));
                xml.push_str("</string>");
            }
            XmlValue::Torrent => {
                xml.push_str("<base64>");
                body = body.bytes(std::mem::take(&mut xml)).payload_base64();
                xml.push_str("</base64>");
            }
        }
        xml.push_str("</value></param>");
    }
    xml.push_str("</params></methodCall>");
    body.bytes(xml)
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn source_url(request: &PluginDownloadClientAddRequest) -> Option<String> {
    match request.source.kind {
        DownloadInputKind::MagnetUri => request
            .source
            .magnet_uri
            .clone()
            .or_else(|| request.source.download_url.clone()),
        DownloadInputKind::TorrentUrl
        | DownloadInputKind::TorrentFile
        | DownloadInputKind::TorrentBytes => request
            .source
            .torrent_url
            .clone()
            .or_else(|| request.source.download_url.clone())
            .or_else(|| request.source.magnet_uri.clone()),
        DownloadInputKind::Nzb | DownloadInputKind::NzbUrl | DownloadInputKind::HttpResource => {
            None
        }
    }
}

fn decode_category(value: &str) -> String {
    urlencoding::decode(value)
        .map(|value| value.into_owned())
        .unwrap_or_else(|_| value.to_string())
}

/// The release's hash first, then the magnet's `btih` (hex or base32), then
/// SHA-1 of the bencoded `info` dictionary. The same three sources, in the same
/// order, that the aria2, flood, and qBittorrent plugins resolve.
fn derive_info_hash(
    request: &PluginDownloadClientAddRequest,
    torrent: Option<&Payload>,
) -> Result<Option<String>, PayloadError> {
    let known = request
        .release
        .info_hash_v1
        .clone()
        .or_else(|| request.release.info_hash_hint.clone())
        .map(|value| normalize_hash(&value))
        .filter(|value| value.len() == 40)
        .or_else(|| {
            [
                request.source.magnet_uri.as_deref(),
                request.source.download_url.as_deref(),
                request.source.torrent_url.as_deref(),
            ]
            .into_iter()
            .flatten()
            .find_map(parse_magnet_info_hash)
        });
    match (known, torrent) {
        (None, Some(torrent)) => torrent_info_hash(torrent),
        (known, _) => Ok(known),
    }
}

fn parse_magnet_info_hash(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if !trimmed
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"magnet:?"))
    {
        return None;
    }
    for part in trimmed[8..].split('&') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        if !key.eq_ignore_ascii_case("xt") && !key.eq_ignore_ascii_case("xt.1") {
            continue;
        }
        let decoded = percent_decode(value);
        if !decoded
            .as_bytes()
            .get(..9)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"urn:btih:"))
        {
            continue;
        }
        if let Some(hash) = normalize_btih(&decoded[9..]) {
            return Some(hash);
        }
    }
    None
}

fn normalize_btih(value: &str) -> Option<String> {
    let value = value.trim();
    if value.len() == 40 && value.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Some(value.to_ascii_lowercase());
    }
    if value.len() == 32 {
        let decoded = decode_base32(value)?;
        if decoded.len() == 20 {
            return Some(to_lower_hex(&decoded));
        }
    }
    None
}

/// RFC 4648 base32 without padding, the second `btih` encoding a magnet may
/// carry.
fn decode_base32(value: &str) -> Option<Vec<u8>> {
    let mut bits = 0u32;
    let mut pending = 0u32;
    let mut out = Vec::with_capacity(value.len() * 5 / 8);
    for ch in value.chars() {
        if ch == '=' {
            break;
        }
        let index = match ch {
            'A'..='Z' => ch as u32 - 'A' as u32,
            'a'..='z' => ch as u32 - 'a' as u32,
            '2'..='7' => ch as u32 - '2' as u32 + 26,
            _ => return None,
        };
        bits = (bits << 5) | index;
        pending += 5;
        if pending >= 8 {
            pending -= 8;
            out.push((bits >> pending) as u8);
        }
    }
    Some(out)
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

fn to_lower_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(nibble_to_hex(byte >> 4));
        out.push(nibble_to_hex(byte & 0x0f));
    }
    out
}

fn nibble_to_hex(nibble: u8) -> char {
    char::from_digit(u32::from(nibble), 16).unwrap_or('0')
}

fn normalize_hash(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn non_empty(value: String) -> Option<String> {
    (!value.trim().is_empty()).then_some(value)
}

fn path_looks_like_file(path: &str) -> bool {
    let Some(last) = path.trim_end_matches('/').rsplit('/').next() else {
        return false;
    };
    last.contains('.')
}

trait IfEmpty {
    fn if_empty(self, fallback: &str) -> String;
}

impl IfEmpty for String {
    fn if_empty(self, fallback: &str) -> String {
        if self.is_empty() {
            fallback.to_string()
        } else {
            self
        }
    }
}

fn version_lt(left: &str, right: &str) -> bool {
    let parse = |value: &str| -> Vec<u32> {
        value
            .split('.')
            .map(|part| part.parse::<u32>().unwrap_or_default())
            .collect()
    };
    let left = parse(left);
    let right = parse(right);
    for index in 0..left.len().max(right.len()) {
        let l = left.get(index).copied().unwrap_or_default();
        let r = right.get(index).copied().unwrap_or_default();
        if l != r {
            return l < r;
        }
    }
    false
}

fn config_value(key: &str) -> Option<String> {
    config::get(key)
        .ok()
        .flatten()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// A text setting whose stored empty value means "none": a key the host
/// stored, even empty, is the operator's choice; only an absent key takes
/// `default`.
fn config_text_or(key: &str, default: &str) -> String {
    stored_text_or(config::get(key).ok().flatten(), default)
}

fn stored_text_or(stored: Option<String>, default: &str) -> String {
    stored.map_or_else(|| default.to_string(), |value| value.trim().to_string())
}

fn config_bool(key: &str, default: bool) -> bool {
    config_value(key)
        .map(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(default)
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
        host_binding: None,
        role: None,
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

fn is_localhost_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("://localhost") || lower.contains("://127.0.0.1") || lower.contains("://[::1]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_empty_category_means_none_and_only_an_absent_one_takes_the_default() {
        assert_eq!(stored_text_or(None, "scryer-tv"), "scryer-tv");
        assert_eq!(stored_text_or(Some(String::new()), "scryer-tv"), "");
        assert_eq!(stored_text_or(Some("  ".to_string()), "scryer-tv"), "");
        assert_eq!(
            stored_text_or(Some(" sonarr ".to_string()), "scryer-tv"),
            "sonarr"
        );
    }

    const NOW: i64 = 1_700_000_000;

    #[test]
    fn descriptor_advertises_non_destructive_import_marking() {
        let ProviderDescriptor::DownloadClient(download_client) = build_descriptor().provider
        else {
            panic!("rTorrent descriptor must be a download client");
        };

        assert!(
            download_client.capabilities.mark_imported_non_destructive,
            "post-import category and view updates do not delete the rTorrent payload"
        );
    }

    fn add_request(kind: &str) -> PluginDownloadClientAddRequest {
        serde_json::from_str(&format!(
            r#"{{"source":{{"kind":"{kind}"}},"release":{{}},
                "title":{{"title_name":"Placeholder Title","media_facet":"tv"}},"routing":{{}}}}"#
        ))
        .expect("a minimal add request")
    }

    // -----------------------------------------------------------------------
    // Info-hash derivation
    // -----------------------------------------------------------------------

    #[test]
    fn the_release_hash_still_wins_when_scryer_supplies_one() {
        let mut request = add_request("magnet_uri");
        request.release.info_hash_v1 = Some("ABCDEF0123456789ABCDEF0123456789ABCDEF01".to_string());
        request.source.magnet_uri =
            Some("magnet:?xt=urn:btih:1111111111111111111111111111111111111111".to_string());
        assert_eq!(
            known_hash(&request).as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef01")
        );
    }

    #[test]
    fn a_magnets_btih_identifies_the_item_without_a_release_hash() {
        let mut request = add_request("magnet_uri");
        request.source.magnet_uri = Some(
            "magnet:?xt=urn:btih:ABCDEF0123456789ABCDEF0123456789ABCDEF01&dn=placeholder"
                .to_string(),
        );
        assert_eq!(
            known_hash(&request).as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef01")
        );
    }

    #[test]
    fn a_percent_encoded_base32_btih_is_decoded_to_hex() {
        // The base32 form of d8f95f33... below, as a magnet may spell it.
        let mut request = add_request("magnet_uri");
        request.source.magnet_uri =
            Some("magnet:?xt=urn%3Abtih%3A3D4V6M7RB4YS5E6FIACUC6RJOPXIWKJW".to_string());
        assert_eq!(
            known_hash(&request).as_deref(),
            Some("d8f95f33f10f312e93c54005417a2973ee8b2936")
        );
    }

    fn known_hash(request: &PluginDownloadClientAddRequest) -> Option<String> {
        derive_info_hash(request, None).expect("nothing to read")
    }

    #[test]
    fn uploaded_torrent_bytes_are_hashed_over_the_bencoded_info_value() {
        // A synthetic single-file torrent. Its `info` value is
        // `d6:lengthi12345e4:name14:synthetic.file12:piece lengthi16384e6:pieces20:01234567890123456789e`
        // and `shasum -a 1` over exactly those 93 bytes gives the hash below.
        let torrent = Payload::from_base64(STANDARD.encode(
            "d8:announce22:http://tracker.invalid4:infod6:lengthi12345e4:name14:synthetic.file12:piece lengthi16384e6:pieces20:01234567890123456789ee",
        ))
        .expect("base64");
        let request = add_request("torrent_bytes");
        assert_eq!(
            derive_info_hash(&request, Some(&torrent))
                .expect("a readable torrent")
                .as_deref(),
            Some("d8f95f33f10f312e93c54005417a2973ee8b2936")
        );
    }

    #[test]
    fn a_url_only_source_derives_no_hash() {
        let mut request = add_request("torrent_url");
        request.source.torrent_url = Some("http://tracker.invalid/file.torrent".to_string());
        assert_eq!(known_hash(&request), None);
    }

    #[test]
    fn a_call_leaves_a_place_for_the_torrent_as_base64() {
        assert_eq!(
            xml_call(
                "load.raw_start",
                &[
                    XmlValue::String(String::new()),
                    XmlValue::Torrent,
                    XmlValue::String("d.custom1.set=a&b".to_string()),
                ],
            ),
            PayloadBody::new()
                .bytes(concat!(
                    r#"<?xml version="1.0"?><methodCall><methodName>load.raw_start</methodName><params>"#,
                    "<param><value><string></string></value></param>",
                    "<param><value><base64>",
                ))
                .payload_base64()
                .bytes(concat!(
                    "</base64></value></param>",
                    "<param><value><string>d.custom1.set=a&amp;b</string></value></param>",
                    "</params></methodCall>",
                ))
        );
    }

    fn finished_torrent(ratio_per_mille: i64) -> RTorrentTorrent {
        RTorrentTorrent {
            name: "Movie".to_string(),
            hash: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            path: "/downloads/Movie".to_string(),
            total_size: 1_000,
            remaining_size: 0,
            ratio: ratio_per_mille,
            is_active: true,
            is_finished: true,
            finished_time: NOW - 600,
            ..RTorrentTorrent::default()
        }
    }

    fn completed_torrent(hash: &str, category: &str, finished_time: i64) -> RTorrentTorrent {
        RTorrentTorrent {
            hash: hash.to_string(),
            category: category.to_string(),
            finished_time,
            ..finished_torrent(0)
        }
    }

    fn config_with_categories(category: &str) -> RTorrentConfig {
        RTorrentConfig {
            rpc_url: "http://rtorrent/RPC2".to_string(),
            username: String::new(),
            password: String::new(),
            category: category.to_string(),
            post_import_category: String::new(),
            directory: "/downloads".to_string(),
            recent_priority: 2,
            older_priority: 1,
            add_stopped: false,
        }
    }

    #[test]
    fn feedback_scope_intersects_the_configured_category_allowlist() {
        let movies_and_anime = PluginDownloadFeedbackScope {
            categories: vec!["movies".to_string(), "anime".to_string()],
        };
        let anime_only = PluginDownloadFeedbackScope {
            categories: vec!["anime".to_string()],
        };
        let all_categories = PluginDownloadFeedbackScope::default();
        let config = config_with_categories("movies, anime");
        let movies = completed_torrent("movies", "movies", NOW);
        let anime = completed_torrent("anime", "anime", NOW);
        let series = completed_torrent("series", "series", NOW);

        assert!(category_allowed("movies, anime", "movies"));
        assert!(category_allowed("movies, anime", "anime"));
        assert!(!category_allowed("movies, anime", "series"));
        assert!(torrent_matches_feedback_scope(
            &config,
            Some(&movies_and_anime),
            &movies
        ));
        assert!(torrent_matches_feedback_scope(
            &config,
            Some(&anime_only),
            &anime
        ));
        assert!(!torrent_matches_feedback_scope(
            &config,
            Some(&anime_only),
            &movies
        ));
        assert!(!torrent_matches_feedback_scope(
            &config,
            Some(&movies_and_anime),
            &series
        ));
        assert!(torrent_matches_feedback_scope(
            &config,
            Some(&all_categories),
            &anime
        ));
    }

    #[test]
    fn feedback_scope_uses_the_original_category_after_post_import_move() {
        let config = config_with_categories("movies, anime");
        let anime_only = PluginDownloadFeedbackScope {
            categories: vec!["anime".to_string()],
        };
        let movies_only = PluginDownloadFeedbackScope {
            categories: vec!["movies".to_string()],
        };
        let imported_anime = RTorrentTorrent {
            category: "scryer-imported".to_string(),
            routing_category: "anime".to_string(),
            ..completed_torrent("anime", "anime", NOW)
        };

        assert!(torrent_matches_feedback_scope(
            &config,
            Some(&anime_only),
            &imported_anime
        ));
        assert!(!torrent_matches_feedback_scope(
            &config,
            Some(&movies_only),
            &imported_anime
        ));
        assert!(torrent_matches_feedback_scope(
            &config,
            None,
            &imported_anime
        ));
        assert_eq!(
            torrent_to_item(imported_anime).category.as_deref(),
            Some("scryer-imported")
        );
    }

    /// Regression for gate run 1789492238173591000: rTorrent still held the imported torrent, but
    /// the post-import relabel pushed it outside the configured allowlist, so every listing
    /// entry point dropped it and Scryer's tracker ended the binding on the next tick.
    #[test]
    fn post_import_relabel_without_a_routing_stash_stays_in_the_listings() {
        let mut config = config_with_categories("movies, anime");
        config.post_import_category = "scryer-done".to_string();
        // Routing stash missing: the post-import label is the only category left.
        let imported = RTorrentTorrent {
            name: "Example.Synthetic.Series.S01E02.1080p-SYNTH".to_string(),
            category: "scryer-done".to_string(),
            routing_category: String::new(),
            ..completed_torrent("f00dbabe", "scryer-done", NOW)
        };

        // Queue listing (unscoped): `list_queue` keeps it, which is what the
        // seeding hold reads and what the tracker treats as authoritative.
        assert!(torrent_matches_scope(&config, &imported));
        assert!(torrent_matches_feedback_scope(&config, None, &imported));
        // Scoped listings (queue, history, completed, recent-completed all use this predicate):
        // the original scope is unknowable without the stash, so every scope keeps naming it
        // rather than ending its binding.
        let movies_only = PluginDownloadFeedbackScope {
            categories: vec!["movies".to_string()],
        };
        assert!(torrent_matches_feedback_scope(
            &config,
            Some(&movies_only),
            &imported
        ));
        // With the stash present the relabel resolves to its original category and scoping is
        // unchanged: an anime torrent stays out of the movies scope.
        let stashed = RTorrentTorrent {
            category: "scryer-done".to_string(),
            routing_category: "anime".to_string(),
            ..completed_torrent("0ddba11", "scryer-done", NOW)
        };
        assert!(!torrent_matches_feedback_scope(
            &config,
            Some(&movies_only),
            &stashed
        ));
        // Completed listing: `completed_feedback_torrents` keeps finished torrents that pass the
        // same scope check, so the completed/history feed keeps naming it too.
        assert!(imported.is_finished);
        assert_eq!(
            torrent_to_completed(imported.clone()).client_item_id,
            "f00dbabe"
        );
        // The marker survives as data on the returned item rather than as a reason to omit it.
        assert_eq!(
            torrent_to_item(imported).category.as_deref(),
            Some("scryer-done")
        );

        // The pre-existing routing allowlist is untouched: a genuinely foreign label still filters.
        let foreign = completed_torrent("beefcafe", "series", NOW);
        assert!(!torrent_matches_scope(&config, &foreign));
    }

    #[test]
    fn add_commands_store_the_routing_category_in_a_named_custom_field() {
        let commands = command_list("anime", 2, "").unwrap();
        assert!(commands.contains(&"d.custom1.set=anime".to_string()));
        assert!(commands.contains(&format!("d.custom.set={ROUTING_CATEGORY_CUSTOM_KEY},anime")));
    }

    #[test]
    fn an_ordinary_label_and_directory_are_sent_as_they_are() {
        assert_eq!(
            command_list("scryer-tv", 3, "/data/Séries/a$b=#{1}").unwrap(),
            [
                "d.custom1.set=scryer-tv",
                "d.custom.set=scryer.routing_category,scryer-tv",
                "d.priority.set=3",
                "d.directory.set=/data/Séries/a$b=#{1}",
            ]
        );
        assert_eq!(command_argument(" tv ").as_deref(), Some(" tv "));
        assert_eq!(command_argument("~/tv").as_deref(), Some("~/tv"));
    }

    #[test]
    fn a_label_or_directory_stays_one_argument() {
        for (value, argument) in [
            ("tv;execute=touch,/x", r#""tv;execute=touch,/x""#),
            ("movies, anime", r#""movies, anime""#),
            ("/data/My Shows", r#""/data/My Shows""#),
            (r#"a";execute=x;""#, r#""a\";execute=x;\"""#),
            (r"a\", r#""a\\""#),
            (r#"\";x=y"#, r#""\\\";x=y""#),
            ("{a}", r#""{a}""#),
            ("(execute,x)", r#""(execute,x)""#),
        ] {
            assert_eq!(
                command_list(value, 2, value).unwrap(),
                [
                    format!("d.custom1.set={argument}"),
                    format!("d.custom.set={ROUTING_CATEGORY_CUSTOM_KEY},{argument}"),
                    format!("d.directory.set={argument}"),
                ]
            );
        }
    }

    #[test]
    fn a_value_rtorrent_would_run_or_cannot_hold_is_refused() {
        for value in ["$execute=x", " $cat=x", "tv\nexecute=x", "tv\r", "a\0b"] {
            for commands in [command_list(value, 2, ""), command_list("tv", 2, value)] {
                let error = scryer_plugin_pdk::error::plugin_error_from(&commands.unwrap_err());
                assert_eq!(error.code, PluginErrorCode::Permanent, "{value:?}");
            }
        }
    }

    #[test]
    fn completed_feedback_is_newest_first_stable_and_bounded() {
        let mut torrents = vec![
            completed_torrent("z-new", "movies", NOW - 10),
            completed_torrent("a-new", "movies", NOW - 10),
            completed_torrent("old", "movies", NOW - 20),
            RTorrentTorrent {
                hash: "unfinished".to_string(),
                is_finished: false,
                finished_time: 0,
                ..finished_torrent(0)
            },
        ];
        torrents.retain(|torrent| torrent.is_finished);
        sort_torrents_by_completion(&mut torrents);
        let mut downloads = torrents
            .into_iter()
            .map(torrent_to_completed)
            .collect::<Vec<_>>();
        downloads.truncate(2);

        assert_eq!(
            downloads
                .iter()
                .map(|download| download.client_item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a-new", "z-new"]
        );
        assert_eq!(downloads[0].completed_at.as_deref(), Some("1699999990"));
    }

    #[test]
    fn can_remove_is_false_while_the_download_is_unfinished() {
        let torrent = RTorrentTorrent {
            is_finished: false,
            remaining_size: 500,
            ..finished_torrent(0)
        };
        assert_eq!(
            derive_can_remove_with_config(
                &torrent,
                Some(RTorrentSeedConfig {
                    ratio: Some(1.0),
                    seed_time_seconds: None,
                }),
                NOW
            ),
            Some(false)
        );
    }

    #[test]
    fn can_remove_is_false_while_seeding_towards_an_unmet_ratio_goal() {
        assert_eq!(
            derive_can_remove_with_config(
                &finished_torrent(400),
                Some(RTorrentSeedConfig {
                    ratio: Some(2.0),
                    seed_time_seconds: None,
                }),
                NOW
            ),
            Some(false)
        );
    }

    #[test]
    fn can_remove_is_true_once_the_ratio_goal_is_met() {
        assert_eq!(
            derive_can_remove_with_config(
                &finished_torrent(2_100),
                Some(RTorrentSeedConfig {
                    ratio: Some(2.0),
                    seed_time_seconds: None,
                }),
                NOW
            ),
            Some(true)
        );
    }

    #[test]
    fn can_remove_is_true_once_the_seed_time_goal_elapsed() {
        let torrent = RTorrentTorrent {
            finished_time: NOW - 7_200,
            ..finished_torrent(10)
        };
        assert_eq!(
            derive_can_remove_with_config(
                &torrent,
                Some(RTorrentSeedConfig {
                    ratio: None,
                    seed_time_seconds: Some(3_600),
                }),
                NOW
            ),
            Some(true)
        );
    }

    #[test]
    fn can_remove_is_unknown_without_a_stored_goal() {
        // rTorrent exposes no per-torrent limit, so a torrent Scryer did not add (or whose
        // stashed goal was lost) is unknowable here.
        assert_eq!(
            derive_can_remove_with_config(&finished_torrent(5_000), None, NOW),
            None
        );
    }

    #[test]
    fn can_remove_is_unknown_when_only_a_seed_time_goal_exists_without_a_finish_timestamp() {
        let torrent = RTorrentTorrent {
            finished_time: 0,
            ..finished_torrent(10)
        };
        assert_eq!(
            derive_can_remove_with_config(
                &torrent,
                Some(RTorrentSeedConfig {
                    ratio: None,
                    seed_time_seconds: Some(3_600),
                }),
                NOW
            ),
            None
        );
    }

    #[test]
    fn can_move_files_tracks_data_completeness_not_seeding() {
        let item = torrent_to_item(finished_torrent(10));
        assert_eq!(item.can_move_files, Some(true));
        // No stored goal in the test host, so the seeding verdict is unknown.
        assert_eq!(item.can_remove, None);
    }

    #[test]
    fn seed_time_is_derived_from_the_finished_timestamp() {
        let torrent = RTorrentTorrent {
            finished_time: NOW - 900,
            ..finished_torrent(10)
        };
        assert_eq!(seed_time_seconds(&torrent, NOW), Some(900));
        let unfinished = RTorrentTorrent {
            is_finished: false,
            ..torrent
        };
        assert_eq!(seed_time_seconds(&unfinished, NOW), None);
    }

    #[test]
    fn is_private_maps_present_true_present_false_and_absent() {
        let map = |is_private: Option<bool>| {
            let torrent = RTorrentTorrent {
                is_private,
                ..finished_torrent(10)
            };
            torrent_to_item(torrent).torrent.unwrap().is_private
        };
        assert_eq!(map(Some(true)), Some(true));
        assert_eq!(map(Some(false)), Some(false));
        assert_eq!(map(None), None);
    }

    #[test]
    fn is_private_column_is_optional_in_the_multicall_response() {
        let without_private = r#"<?xml version="1.0"?><methodResponse><params><param><value><array><data>
            <value><array><data>
                <value><string>Movie</string></value>
                <value><string>ABCDEF0123456789ABCDEF0123456789ABCDEF01</string></value>
                <value><string>/downloads/Movie</string></value>
                <value><string></string></value>
                <value><string></string></value>
                <value><i8>1000</i8></value>
                <value><i8>0</i8></value>
                <value><i8>0</i8></value>
                <value><i8>1500</i8></value>
                <value><i8>1</i8></value>
                <value><i8>1</i8></value>
                <value><i8>1</i8></value>
                <value><i8>1699999000</i8></value>
            </data></array></value>
        </data></array></value></param></params></methodResponse>"#;
        let torrents = parse_torrents(without_private).unwrap();
        assert_eq!(torrents.len(), 1);
        assert_eq!(torrents[0].is_private, None);
    }
    fn code_of(error: &Error) -> PluginErrorCode {
        scryer_plugin_pdk::error::plugin_error_from(error).code
    }

    #[test]
    fn a_refused_basic_auth_login_is_an_invalid_username_or_password() {
        let mut config = config_with_categories("");
        config.username = "fixture-user".to_string();
        config.password = "fixture-pass".to_string();
        let error = http_failure(&config, 401, None, "<html>401 Unauthorized</html>");
        let report = scryer_plugin_pdk::error::plugin_error_from(&error);
        assert_eq!(
            report.code,
            PluginErrorCode::from(codes::INVALID_USERNAME_PASSWORD)
        );
        assert!(!report.public_message.contains("fixture-pass"));
        assert!(!report.public_message.contains("Unauthorized"));

        let anonymous = http_failure(&config_with_categories(""), 401, None, "");
        assert_eq!(code_of(&anonymous), PluginErrorCode::AuthFailed);
    }

    #[test]
    fn http_failures_carry_the_code_the_operator_can_act_on() {
        let config = config_with_categories("");
        assert_eq!(
            code_of(&http_failure(&config, 404, None, "")),
            PluginErrorCode::from(codes::ENDPOINT_NOT_FOUND)
        );
        assert_eq!(
            code_of(&http_failure(&config, 302, None, "")),
            PluginErrorCode::from(codes::ENDPOINT_NOT_FOUND)
        );
        let limited = scryer_plugin_pdk::error::plugin_error_from(&http_failure(
            &config,
            429,
            Some("30"),
            "",
        ));
        assert_eq!(limited.code, PluginErrorCode::RateLimited);
        assert_eq!(limited.retry_after_seconds, Some(30));
        assert_eq!(
            code_of(&http_failure(&config, 503, None, "")),
            PluginErrorCode::UpstreamUnavailable
        );
    }

    #[test]
    fn faults_and_unreadable_bodies_map_to_their_codes() {
        assert_eq!(
            code_of(&fault_error(
                "load.raw_start",
                "-503",
                "Could not create download"
            )),
            PluginErrorCode::from(codes::DOWNLOAD_REJECTED)
        );
        assert_eq!(
            code_of(&fault_error("d.erase", "-501", "Could not find info-hash.")),
            PluginErrorCode::from(codes::ITEM_NOT_FOUND)
        );
        assert_eq!(
            code_of(&fault_error("system.client_version", "-1", "boom")),
            PluginErrorCode::Temporary
        );
        assert_eq!(
            code_of(&parse_xml("not xml <").unwrap_err()),
            PluginErrorCode::from(codes::INVALID_RESPONSE)
        );
        assert_eq!(
            code_of(&parse_xml("<!DOCTYPE html><html><body>").unwrap_err()),
            PluginErrorCode::from(codes::ENDPOINT_NOT_FOUND)
        );
    }
}

// ---------------------------------------------------------------------------
// `scryer:download-client/download-client@1.1.0`
// ---------------------------------------------------------------------------
//
// Transport only. Every operation above is untouched — the same URLs, headers,
// status rules and plugin state. What changed is how the host reaches them: a
// `process` export carrying the very command envelope the Preview 1 runner
// already moved over stdin/stdout, instead of a `main` reading stdin.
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
        add: |request| to_plugin_result(add(request)),
        list_queue: || to_plugin_result(list_queue(None)),
        list_history: || to_plugin_result(list_history()),
        list_completed: || to_plugin_result(list_completed(None, None)),
        list_recent_completed: Some(|request| {
            to_plugin_result(list_completed(None, Some(request.limit)))
        }),
        scoped: Some(ScopedDownloadListings {
            list_queue: |request| {
                to_plugin_result(list_queue(Some(&request.scope)).map(scoped_response))
            },
            list_completed: |request| {
                to_plugin_result(list_completed(Some(&request.scope), None).map(scoped_response))
            },
            list_recent_completed: |request| {
                to_plugin_result(
                    list_completed(Some(&request.scope), Some(request.limit)).map(scoped_response),
                )
            },
        }),
        control: |request| to_plugin_result(control(request)),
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
