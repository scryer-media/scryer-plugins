use notify_common::*;
use scryer_plugin_pdk::error::structured_plugin_error;
use scryer_plugin_pdk::json::{content_type, describe_answer};

wit_bindgen::generate!({
    // Fully qualified: `path` resolves several packages, so a bare world name is
    // ambiguous even though only one of them declares a world.
    world: "scryer:notification/notification@1.1.0",
    // The shared `scryer:host` and `scryer:payload` packages are listed first
    // so the family package's imports resolve against them.
    path: ["../../pdk/scryer-plugin-pdk/wit/host-v1.0.0", "../../pdk/scryer-plugin-pdk/wit/payload-v1.0.0", "../../pdk/scryer-plugin-pdk/wit/notification-v1.1.0"],
    // The shared packages are WIT packages of their own, so wit-bindgen
    // asks explicitly whether to generate for them. Yes: the PDK holds only a
    // `fn` pointer and the entry macro binds it to this module's
    // `scryer::host::services::host-call`.
    generate_all,
});

scryer_plugin_pdk::scryer_notification_v1_1_component_main!(
    descriptor = build_descriptor,
    handler = handle_notification_command,
);

const PLEX_CLIENT_IDENTIFIER: &str = "scryer";
const PLEX_PRODUCT: &str = "Scryer";
const PLEX_PLATFORM: &str = "Scryer";
const PLEX_PLATFORM_VERSION: &str = "0";
const PLEX_VERSION: &str = "0";
const PLEX_PINS_URL: &str = "https://plex.tv/api/v2/pins";
const PLEX_RESOURCES_URL: &str = "https://plex.tv/api/v2/resources";
const PLEX_SIGN_IN_URL: &str = "https://app.plex.tv/auth/#!";

fn build_descriptor() -> PluginDescriptor {
    let mut descriptor = build_notification_descriptor(
        "plex",
        "Plex Media Server",
        env!("CARGO_PKG_VERSION"),
        "plex",
        vec![NotificationDeliveryMode::MediaServerUpdate],
        vec![NotificationPayloadFormat::StructuredJson],
        config_fields(),
        false,
        false,
    );
    add_notification_allowed_hosts(&mut descriptor, &["app.plex.tv", "plex.tv"]);
    descriptor
}

fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        field(
            "base_url",
            "Base URL",
            ConfigFieldType::String,
            true,
            None,
            Some("Plex server URL, for example http://plex:32400."),
        ),
        field(
            "api_key",
            "API Key",
            ConfigFieldType::Password,
            false,
            None,
            Some("Plex token supplied by the Scryer media server integration."),
        ),
        field("host", "Host", ConfigFieldType::String, false, None, None),
        field(
            "port",
            "Port",
            ConfigFieldType::Number,
            false,
            Some("32400"),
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
        field(
            "url_base",
            "URL Base",
            ConfigFieldType::String,
            false,
            None,
            None,
        ),
        field(
            "auth_token",
            "Auth Token",
            ConfigFieldType::Password,
            false,
            None,
            None,
        ),
        field(
            "update_library",
            "Update Library",
            ConfigFieldType::Bool,
            false,
            Some("true"),
            None,
        ),
        field(
            "section_ids",
            "Section IDs",
            ConfigFieldType::String,
            false,
            None,
            Some(
                "Optional comma, semicolon, or newline separated Plex library section IDs. Leave blank to discover TV libraries automatically.",
            ),
        ),
        field(
            "path_mappings",
            "Path Mappings",
            ConfigFieldType::Multiline,
            false,
            None,
            Some(
                "Map Scryer-visible paths to Plex-visible paths using SOURCE => DESTINATION lines.",
            ),
        ),
        field(
            "map_from",
            "Map Paths From",
            ConfigFieldType::String,
            false,
            None,
            None,
        ),
        field(
            "map_to",
            "Map Paths To",
            ConfigFieldType::String,
            false,
            None,
            None,
        ),
    ]
}

fn send_notification(
    req: &PluginNotificationRequest,
) -> Result<PluginNotificationResponse, PluginError> {
    validate_plex_config().map_err(config_error)?;
    if !config_bool("update_library") || !should_update_library(req) {
        return Ok(ok_response());
    }
    let path_mappings = configured_path_mappings().map_err(config_error)?;
    let paths: Vec<String> = refresh_paths(req)
        .iter()
        .map(|path| map_path(path, &path_mappings))
        .collect();
    let section_types = section_types_for_request(req);
    let mut targets: Vec<PlexRefreshTarget> = Vec::new();
    let lookups: Vec<Option<&str>> = if paths.is_empty() {
        vec![None]
    } else {
        paths.iter().map(|path| Some(path.as_str())).collect()
    };
    for (index, path) in lookups.into_iter().enumerate() {
        match refresh_targets(path, &section_types) {
            Ok(found) => {
                // Only the first folder may fall back to refreshing every
                // section. A moved title's old folder that no section holds
                // has nothing in Plex to clean up.
                if index > 0 && found.iter().all(|target| target.path.is_none()) {
                    continue;
                }
                for target in found {
                    if !targets.iter().any(|known| {
                        known.section_id == target.section_id && known.path == target.path
                    }) {
                        targets.push(target);
                    }
                }
            }
            // The section lookup is one request: its failure is the send's
            // failure, classified (credential, endpoint, transport, body).
            Err(error) => return Err(request_failure(&error)),
        }
    }
    if targets.iter().any(|target| target.path.is_some()) && !supports_partial_refresh() {
        let mut sections = std::collections::BTreeSet::new();
        for target in &mut targets {
            target.path = None;
        }
        targets.retain(|target| sections.insert(target.section_id.clone()));
    }
    let mut outcomes = Vec::new();
    let mut full_sections: std::collections::BTreeSet<_> = targets
        .iter()
        .filter(|target| target.path.is_none())
        .map(|target| target.section_id.clone())
        .collect();
    let mut fallback_sections = Vec::new();
    for target in targets {
        outcomes.push(refresh_section(&target.section_id, target.path.as_deref()));
        // Plex can accept a folder refresh without discovering a new directory.
        // Keep the section scan fallback, once per affected section.
        if target.path.is_some() && full_sections.insert(target.section_id.clone()) {
            fallback_sections.push(target.section_id);
        }
    }
    for section_id in fallback_sections {
        outcomes.push(refresh_section(&section_id, None));
    }
    // A single refresh is a single request: its failure is the send's failure
    // and carries its code. Several refreshes keep the merged per-request
    // delivery report.
    if outcomes.len() == 1
        && let Some(Err(failure)) = outcomes.pop()
    {
        return Err(failure.error);
    }
    Ok(merge_responses(
        outcomes
            .into_iter()
            .map(|outcome| match outcome {
                Ok(()) => ok_response(),
                Err(failure) => failure.response,
            })
            .collect(),
    ))
}

fn handle_action(action: &PluginActionRequest) -> FnResult<serde_json::Value> {
    let request = action_request_value(action);
    let response = match action_name(&request).as_deref() {
        Some("startOAuth") => start_oauth(),
        Some("continueOAuth") => continue_oauth(&request)?,
        Some("pollOAuth") => poll_oauth(&request)?,
        Some("getOAuthToken") => get_oauth_token(&request)?,
        Some("servers") => servers()?,
        _ => serde_json::json!({}),
    };

    Ok(response)
}

fn start_oauth() -> serde_json::Value {
    serde_json::json!({
        "poll": true,
        "url": append_query(PLEX_PINS_URL, &plex_query_params([("strong", "true".to_string())])),
        "method": "POST",
        "headers": {
            "Accept": "application/json",
        },
    })
}

fn continue_oauth(request: &serde_json::Value) -> Result<serde_json::Value, Error> {
    let callback_url = required_action_param(request, "callbackUrl")?;
    let pin_id = required_action_param(request, "id")?;
    let pin_code = required_action_param(request, "code")?;
    let oauth_url = append_query(
        PLEX_SIGN_IN_URL,
        &plex_query_params([
            ("clientID", PLEX_CLIENT_IDENTIFIER.to_string()),
            ("forwardUrl", callback_url),
            ("code", pin_code),
        ]),
    );

    Ok(serde_json::json!({
        "oauthUrl": oauth_url,
        "pinId": parse_i64(&pin_id)?,
    }))
}

fn poll_oauth(request: &serde_json::Value) -> Result<serde_json::Value, Error> {
    let pin_id = required_action_param(request, "pinId")?;
    let auth_token = plex_auth_token(parse_i64(&pin_id)?)?;
    Ok(serde_json::json!({
        "success": !auth_token.trim().is_empty(),
    }))
}

fn get_oauth_token(request: &serde_json::Value) -> Result<serde_json::Value, Error> {
    let pin_id = required_action_param(request, "pinId")?;
    let auth_token = plex_auth_token(parse_i64(&pin_id)?)?;
    Ok(serde_json::json!({
        "authToken": auth_token,
    }))
}

fn servers() -> Result<serde_json::Value, Error> {
    let Some(auth_token) = plex_token() else {
        return Ok(serde_json::json!({}));
    };
    let url = append_query(
        PLEX_RESOURCES_URL,
        &plex_query_params([
            ("includeHttps", "1".to_string()),
            ("clientID", PLEX_CLIENT_IDENTIFIER.to_string()),
            ("X-Plex-Token", auth_token),
        ]),
    );
    let request = HttpRequest::new(url)
        .with_method("GET")
        .with_header("User-Agent", "scryer-plex-plugin/0.1")
        .with_header("Accept", "application/json");
    let response = http::request::<Vec<u8>>(&request, None)?;
    let status = response.status_code();
    if !(200..300).contains(&status) {
        let described = describe_answer(
            status,
            content_type(response.headers()),
            response.body_len(),
        );
        return Err(structured_plugin_error(http_failure(
            status,
            retry_after_header(response.headers()),
            Credential::ApiKey,
            format!("Plex server discovery failed: {described}"),
        )));
    }

    let resources: serde_json::Value = scryer_plugin_pdk::json::from_slice(response.body_bytes())
        .or_plugin_error(
        codes::INVALID_RESPONSE,
        "plex.tv answered the server discovery with something unreadable",
    )?;
    let options = resources
        .as_array()
        .into_iter()
        .flatten()
        .filter(|resource| bool_member(resource, "owned"))
        .filter(|resource| {
            string_member(resource, &["provides"])
                .map(|provides| provides.split(',').any(|value| value.trim() == "server"))
                .unwrap_or(false)
        })
        .flat_map(server_options)
        .collect::<Vec<_>>();

    Ok(serde_json::json!({
        "options": options,
    }))
}

fn plex_auth_token(pin_id: i64) -> Result<String, Error> {
    let url = append_query(
        &format!("{PLEX_PINS_URL}/{pin_id}"),
        &plex_query_params(std::iter::empty::<(&str, String)>()),
    );
    let request = HttpRequest::new(url)
        .with_method("GET")
        .with_header("User-Agent", "scryer-plex-plugin/0.1")
        .with_header("Accept", "application/json");
    let response = http::request::<Vec<u8>>(&request, None)?;
    let status = response.status_code();
    if !(200..300).contains(&status) {
        let described = describe_answer(
            status,
            content_type(response.headers()),
            response.body_len(),
        );
        let debug = format!("Plex pin lookup failed: {described}");
        // plex.tv answers 404 for a sign-in PIN it no longer knows.
        let error = if status == 404 {
            scryer_plugin_pdk::plugin_error(
                codes::ITEM_NOT_FOUND,
                "the Plex sign-in request has expired; start the sign-in again",
            )
            .debug(redact_secrets(&debug))
            .build()
        } else {
            http_failure(
                status,
                retry_after_header(response.headers()),
                Credential::Unknown,
                debug,
            )
        };
        return Err(structured_plugin_error(error));
    }

    let value: serde_json::Value = scryer_plugin_pdk::json::from_slice(response.body_bytes())
        .or_plugin_error(
            codes::INVALID_RESPONSE,
            "plex.tv answered the sign-in lookup with something unreadable",
        )?;
    Ok(string_member(&value, &["authToken", "auth_token"]).unwrap_or_default())
}

/// One failed library refresh: the typed error a single-refresh send reports,
/// and the delivery entry a multi-refresh send merges.
struct RefreshFailure {
    error: PluginError,
    response: PluginNotificationResponse,
}

/// The credential a Plex Media Server rejection points at: the configured
/// token, or nothing when none is configured.
fn plex_credential() -> Credential {
    if plex_token().is_some() {
        Credential::ApiKey
    } else {
        Credential::Unknown
    }
}

fn refresh_section(section_id: &str, path: Option<&str>) -> Result<(), Box<RefreshFailure>> {
    let mut params = vec![
        ("X-Plex-Client-Identifier", "scryer".to_string()),
        ("X-Plex-Product", "Scryer".to_string()),
        ("X-Plex-Platform", "Scryer".to_string()),
        ("X-Plex-Device-Name", "Scryer".to_string()),
        ("X-Plex-Version", "0".to_string()),
    ];
    if let Some(token) = plex_token() {
        params.push(("X-Plex-Token", token));
    }
    if let Some(path) = path {
        params.push(("path", path.to_string()));
    }
    let url = append_query(
        &format!("{}/library/sections/{section_id}/refresh", base_url()),
        &params,
    );
    let request = HttpRequest::new(&url)
        .with_method("POST")
        .with_header("User-Agent", "scryer-notification-plugin/0.1");
    match http::request::<Vec<u8>>(&request, Some(Vec::new())) {
        Ok(response) => {
            let status = response.status_code();
            if (200..300).contains(&status) {
                return Ok(());
            }
            let described = describe_answer(
                status,
                content_type(response.headers()),
                response.body_len(),
            );
            Err(Box::new(RefreshFailure {
                error: http_failure(
                    status,
                    retry_after_header(response.headers()),
                    plex_credential(),
                    format!("Plex library refresh failed: {described}"),
                ),
                response: error_response(described, Some(format!("http_{status}"))),
            }))
        }
        Err(error) => Err(Box::new(RefreshFailure {
            error: request_failure(&error),
            response: error_response(format!("request failed: {error}"), None),
        })),
    }
}

fn base_url() -> String {
    if let Some(base_url) = config_value("base_url").and_then(|value| normalize_base_url(&value)) {
        return base_url;
    }

    let host = required_config("host").unwrap_or_default();
    let port = config_i64("port", 32400);
    let url_base = config_value("url_base").unwrap_or_default();
    legacy_base_url(config_bool("use_ssl"), &host, port, &url_base)
}

fn legacy_base_url(use_ssl: bool, host: &str, port: i64, url_base: &str) -> String {
    let scheme = if use_ssl { "https" } else { "http" };
    if url_base.is_empty() {
        format!("{scheme}://{host}:{port}")
    } else {
        format!("{scheme}://{host}:{port}/{}", url_base.trim_matches('/'))
    }
}

fn normalize_base_url(value: &str) -> Option<String> {
    let normalized = value.trim().trim_end_matches('/').to_string();
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn plex_token() -> Option<String> {
    select_plex_token(config_value("api_key"), config_value("auth_token"))
}

fn select_plex_token(api_key: Option<String>, auth_token: Option<String>) -> Option<String> {
    api_key.or(auth_token)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlexRefreshTarget {
    section_id: String,
    path: Option<String>,
}

#[derive(Debug, Clone)]
struct PlexSection {
    id: String,
    locations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PathMapping {
    source_prefix: String,
    source_prefix_normalized: String,
    destination_prefix: String,
}

fn supports_partial_refresh() -> bool {
    let url = append_query(
        &format!("{}/identity", base_url()),
        &plex_server_query_params(),
    );
    let request = HttpRequest::new(url)
        .with_method("GET")
        .with_header("Accept", "application/json");
    let Ok(response) = http::request::<Vec<u8>>(&request, None) else {
        return false;
    };
    if !(200..300).contains(&response.status_code()) {
        return false;
    }
    let Ok(value) = scryer_plugin_pdk::json::from_slice::<serde_json::Value>(response.body_bytes())
    else {
        return false;
    };
    value
        .pointer("/MediaContainer/version")
        .and_then(serde_json::Value::as_str)
        .is_some_and(version_supports_partial_refresh)
}

fn version_supports_partial_refresh(version: &str) -> bool {
    let core = version.split('-').next().unwrap_or_default();
    let parts = core
        .split('.')
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>();
    matches!(parts, Ok(parts) if parts.len() == 4 && parts.as_slice() >= [1, 20, 0, 3125].as_slice())
}

fn refresh_targets(
    path: Option<&str>,
    section_types: &[&str],
) -> Result<Vec<PlexRefreshTarget>, Error> {
    let ids = config_csv("section_ids");
    if !ids.is_empty() && !ids.iter().any(|id| id.eq_ignore_ascii_case("all")) {
        return Ok(ids
            .into_iter()
            .map(|section_id| PlexRefreshTarget {
                section_id,
                path: path.map(str::to_string),
            })
            .collect());
    }

    let sections = plex_sections(section_types)?;
    if sections.is_empty() {
        return Err(no_matching_sections_error());
    }

    Ok(targets_for_sections(path, &sections))
}

/// Plex has no library section of the kind this title belongs in: the
/// operator has to name the sections to refresh.
fn no_matching_sections_error() -> Error {
    structured_plugin_error(
        scryer_plugin_pdk::plugin_error(
            PluginErrorCode::InvalidConfig,
            "Plex has no library section for this kind of title; set the section IDs to refresh in the Plex settings.",
        )
        .debug("Plex returned no matching library sections")
        .build(),
    )
}

fn targets_for_sections(path: Option<&str>, sections: &[PlexSection]) -> Vec<PlexRefreshTarget> {
    if let Some(path) = path {
        let targets = sections
            .iter()
            .filter(|section| section.matches_path(path))
            .map(|section| PlexRefreshTarget {
                section_id: section.id.clone(),
                path: Some(path.to_string()),
            })
            .collect::<Vec<_>>();
        if !targets.is_empty() {
            return targets;
        }
    }

    sections
        .iter()
        .map(|section| PlexRefreshTarget {
            section_id: section.id.clone(),
            path: None,
        })
        .collect()
}

fn plex_sections(section_types: &[&str]) -> Result<Vec<PlexSection>, Error> {
    let url = append_query(
        &format!("{}/library/sections", base_url()),
        &plex_server_query_params(),
    );
    let request = HttpRequest::new(url)
        .with_method("GET")
        .with_header("User-Agent", "scryer-plex-plugin/0.1")
        .with_header("Accept", "application/json");
    let response = http::request::<Vec<u8>>(&request, None)?;
    let status = response.status_code();
    if !(200..300).contains(&status) {
        let described = describe_answer(
            status,
            content_type(response.headers()),
            response.body_len(),
        );
        return Err(structured_plugin_error(http_failure(
            status,
            retry_after_header(response.headers()),
            plex_credential(),
            format!("Plex library section lookup failed: {described}"),
        )));
    }

    let value: serde_json::Value = scryer_plugin_pdk::json::from_slice(response.body_bytes())
        .or_plugin_error(
            codes::INVALID_RESPONSE,
            "Plex answered the library section lookup with something unreadable",
        )?;
    Ok(parse_plex_sections(&value, section_types))
}

fn parse_plex_sections(value: &serde_json::Value, section_types: &[&str]) -> Vec<PlexSection> {
    let section_values = value
        .pointer("/MediaContainer/Directory")
        .or_else(|| value.pointer("/MediaContainer/_children"))
        .or_else(|| value.get("Directory"))
        .or_else(|| value.get("_children"))
        .and_then(|sections| sections.as_array());

    section_values
        .into_iter()
        .flatten()
        .filter(|section| {
            string_member(section, &["type"]).is_some_and(|section_type| {
                section_types
                    .iter()
                    .any(|expected| section_type.eq_ignore_ascii_case(expected))
            })
        })
        .filter_map(|section| {
            let id = string_member(section, &["key", "id"])?;
            Some(PlexSection {
                id,
                locations: plex_section_locations(section),
            })
        })
        .collect()
}

fn section_types_for_request(req: &PluginNotificationRequest) -> Vec<&'static str> {
    let Some(facet) = req.title.as_ref().map(|title| title.facet.as_str()) else {
        return vec!["show", "movie"];
    };

    if facet.eq_ignore_ascii_case("movie") {
        vec!["movie"]
    } else if facet.eq_ignore_ascii_case("series") {
        vec!["show"]
    } else {
        vec!["show", "movie"]
    }
}

fn plex_section_locations(section: &serde_json::Value) -> Vec<String> {
    section
        .get("Location")
        .or_else(|| section.get("_children"))
        .and_then(|locations| locations.as_array())
        .into_iter()
        .flatten()
        .filter_map(|location| string_member(location, &["path"]))
        .collect()
}

impl PlexSection {
    fn matches_path(&self, path: &str) -> bool {
        let path = normalize_media_path(path);
        self.locations
            .iter()
            .map(|location| normalize_media_path(location))
            .any(|location| {
                path == location
                    || path
                        .strip_prefix(&location)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            })
    }
}

fn normalize_media_path(path: &str) -> String {
    path.replace('\\', "/").trim_end_matches('/').to_string()
}

fn update_path(req: &PluginNotificationRequest) -> Option<String> {
    req.title
        .as_ref()
        .and_then(|title| title.path.clone())
        .or_else(|| {
            req.file.as_ref().and_then(|file| {
                file.primary_path
                    .as_deref()
                    .and_then(parent_directory_for_refresh)
            })
        })
}

/// Every folder Plex has to rescan for this event. A moved title needs its new
/// folder scanned and its old one too, since the old one can sit in another
/// Plex section that would otherwise keep listing the title where it no longer
/// is.
fn refresh_paths(req: &PluginNotificationRequest) -> Vec<String> {
    let title_move = if req.event_type == NotificationEventType::TitleMoved {
        req.title_move.as_ref()
    } else {
        None
    };
    let non_empty = |path: &Option<String>| {
        path.as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_string)
    };

    let mut paths: Vec<String> = title_move
        .and_then(|title_move| non_empty(&title_move.destination_path))
        .or_else(|| update_path(req))
        .into_iter()
        .collect();
    if let Some(source) = title_move.and_then(|title_move| non_empty(&title_move.source_path))
        && !paths.contains(&source)
    {
        paths.push(source);
    }
    paths
}

fn parent_directory_for_refresh(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }

    let separator = trimmed.rfind(['/', '\\'])?;
    if separator == 0 {
        return Some(trimmed[..=separator].to_string());
    }
    Some(trimmed[..separator].to_string())
}

fn map_path(path: &str, mappings: &[PathMapping]) -> String {
    if let Some(mapped_path) = map_path_with_mappings(mappings, path) {
        return mapped_path;
    }

    match (config_value("map_from"), config_value("map_to")) {
        (Some(from), Some(to)) if path.starts_with(&from) => path.replacen(&from, &to, 1),
        _ => path.to_string(),
    }
}

fn validate_plex_config() -> Result<(), String> {
    if config_value("base_url")
        .as_deref()
        .and_then(normalize_base_url)
        .is_none()
    {
        required_config("host")
            .map_err(|_| "plex base_url or host is not configured".to_string())?;

        let port = config_i64("port", 32400);
        if !(1..=65535).contains(&port) {
            return Err("plex port must be between 1 and 65535".to_string());
        }
    }

    configured_path_mappings()?;

    match (config_value("map_from"), config_value("map_to")) {
        (Some(_), Some(_)) | (None, None) => Ok(()),
        (Some(_), None) => Err("plex map_to is required when map_from is configured".to_string()),
        (None, Some(_)) => Err("plex map_from is required when map_to is configured".to_string()),
    }
}

fn configured_path_mappings() -> Result<Vec<PathMapping>, String> {
    config_value("path_mappings")
        .map(|value| parse_path_mappings(&value))
        .transpose()
        .map(Option::unwrap_or_default)
}

fn parse_path_mappings(input: &str) -> Result<Vec<PathMapping>, String> {
    let mut mappings = Vec::new();

    for (index, raw_line) in input.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let Some((source_prefix, destination_prefix)) = line.split_once("=>") else {
            return Err(format!(
                "invalid path mapping on line {}: expected SOURCE => DESTINATION",
                index + 1
            ));
        };
        let source_prefix = source_prefix.trim();
        let destination_prefix = destination_prefix.trim();
        if !is_absolute_path(source_prefix) || !is_absolute_path(destination_prefix) {
            return Err(format!(
                "invalid path mapping on line {}: both sides must be absolute paths",
                index + 1
            ));
        }

        mappings.push(PathMapping {
            source_prefix: trim_trailing_separator(source_prefix),
            source_prefix_normalized: trim_trailing_separator(&normalize_separators(source_prefix)),
            destination_prefix: trim_trailing_separator(destination_prefix),
        });
    }

    mappings.sort_by(|left, right| {
        right
            .source_prefix_normalized
            .len()
            .cmp(&left.source_prefix_normalized.len())
    });

    Ok(mappings)
}

fn map_path_with_mappings(mappings: &[PathMapping], source_path: &str) -> Option<String> {
    let normalized_path = trim_trailing_separator(&normalize_separators(source_path));

    for mapping in mappings {
        if !prefix_matches(&mapping.source_prefix_normalized, &normalized_path) {
            continue;
        }

        let suffix = &normalized_path[mapping.source_prefix_normalized.len()..];
        let preferred_separator = if mapping.destination_prefix.contains('\\')
            && !mapping.destination_prefix.contains('/')
        {
            '\\'
        } else {
            '/'
        };
        let mut converted_suffix = suffix.replace('/', &preferred_separator.to_string());
        if !converted_suffix.is_empty() && !converted_suffix.starts_with(preferred_separator) {
            converted_suffix.insert(0, preferred_separator);
        }
        return Some(format!(
            "{}{}",
            mapping.destination_prefix, converted_suffix
        ));
    }

    None
}

fn prefix_matches(prefix: &str, full_path: &str) -> bool {
    full_path == prefix
        || (full_path.starts_with(prefix)
            && full_path
                .as_bytes()
                .get(prefix.len())
                .is_some_and(|byte| *byte == b'/'))
}

fn is_absolute_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    value.starts_with('/')
        || value.starts_with("\\\\")
        || (bytes.len() >= 3
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
            && bytes[0].is_ascii_alphabetic())
}

fn normalize_separators(value: &str) -> String {
    value.replace('\\', "/")
}

fn trim_trailing_separator(value: &str) -> String {
    if value == "/" {
        return value.to_string();
    }
    value.trim_end_matches(['/', '\\']).to_string()
}

fn should_update_library(req: &PluginNotificationRequest) -> bool {
    matches!(
        req.event_type,
        NotificationEventType::Download
            | NotificationEventType::Upgrade
            | NotificationEventType::ImportComplete
            | NotificationEventType::Rename
            | NotificationEventType::FileDeleted
            | NotificationEventType::FileDeletedForUpgrade
            | NotificationEventType::TitleAdded
            | NotificationEventType::TitleDeleted
            | NotificationEventType::TitleMoved
    )
}

fn plex_query_params(
    extra: impl IntoIterator<Item = (&'static str, String)>,
) -> Vec<(&'static str, String)> {
    let mut params = vec![
        (
            "X-Plex-Client-Identifier",
            PLEX_CLIENT_IDENTIFIER.to_string(),
        ),
        ("X-Plex-Product", PLEX_PRODUCT.to_string()),
        ("X-Plex-Platform", PLEX_PLATFORM.to_string()),
        ("X-Plex-Platform-Version", PLEX_PLATFORM_VERSION.to_string()),
        ("X-Plex-Device-Name", PLEX_PRODUCT.to_string()),
        ("X-Plex-Version", PLEX_VERSION.to_string()),
    ];
    params.extend(extra);
    params
}

fn plex_server_query_params() -> Vec<(&'static str, String)> {
    let mut params = plex_query_params(std::iter::empty::<(&str, String)>());
    if let Some(token) = plex_token() {
        params.push(("X-Plex-Token", token));
    }
    params
}

fn server_options(resource: &serde_json::Value) -> Vec<serde_json::Value> {
    let name = string_member(resource, &["name"]).unwrap_or_else(|| "Plex".to_string());
    resource
        .get("connections")
        .and_then(|connections| connections.as_array())
        .into_iter()
        .flatten()
        .flat_map(|connection| connection_options(&name, connection))
        .collect()
}

fn connection_options(name: &str, connection: &serde_json::Value) -> Vec<serde_json::Value> {
    let uri = string_member(connection, &["uri"]).unwrap_or_default();
    let protocol = string_member(connection, &["protocol"]).unwrap_or_default();
    let address = string_member(connection, &["address"]).unwrap_or_default();
    let port = integer_member(connection, "port").unwrap_or(32400);
    let local = bool_member(connection, "local");
    let is_secure = protocol == "https";
    let host = host_from_uri(&uri).unwrap_or_else(|| address.clone());
    let hint = if is_secure {
        format!("{}, Secure", locality_hint(local))
    } else {
        locality_hint(local).to_string()
    };
    let mut options = vec![serde_json::json!({
        "value": uri,
        "name": format!("{name} ({host})"),
        "hint": hint,
        "additionalProperties": {
            "host": host,
            "port": port,
            "useSsl": is_secure,
        },
    })];

    if is_secure && !address.trim().is_empty() {
        options.push(serde_json::json!({
            "value": format!("http://{address}:{port}"),
            "name": format!("{name} ({address})"),
            "hint": locality_hint(local),
            "additionalProperties": {
                "host": address,
                "port": port,
                "useSsl": false,
            },
        }));
    }

    options
}

fn action_name(request: &serde_json::Value) -> Option<String> {
    string_member(request, &["action", "name", "providerAction"])
}

fn required_action_param(request: &serde_json::Value, key: &str) -> Result<String, Error> {
    action_param(request, key)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| structured_plugin_error(config_error(format!("QueryParam {key} invalid."))))
}

fn action_param(request: &serde_json::Value, key: &str) -> Option<String> {
    request
        .get("query")
        .and_then(|query| string_member(query, &[key]))
        .or_else(|| {
            request
                .get("query_params")
                .and_then(|query| string_member(query, &[key]))
        })
        .or_else(|| string_member(request, &[key]))
}

fn string_member(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| {
            value.get(*key).and_then(|value| match value {
                serde_json::Value::String(value) => Some(value.trim().to_string()),
                serde_json::Value::Number(value) => Some(value.to_string()),
                serde_json::Value::Bool(value) => Some(value.to_string()),
                _ => None,
            })
        })
        .filter(|value| !value.is_empty())
}

fn integer_member(value: &serde_json::Value, key: &str) -> Option<i64> {
    value
        .get(key)
        .and_then(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()))
}

fn bool_member(value: &serde_json::Value, key: &str) -> bool {
    value
        .get(key)
        .and_then(|value| {
            value.as_bool().or_else(|| {
                let value = value.as_str()?.to_ascii_lowercase();
                Some(matches!(value.as_str(), "1" | "true" | "yes" | "on"))
            })
        })
        .unwrap_or(false)
}

fn parse_i64(value: &str) -> Result<i64, Error> {
    value
        .parse::<i64>()
        .map_err(|_| structured_plugin_error(config_error("QueryParam id invalid.")))
}

fn host_from_uri(uri: &str) -> Option<String> {
    let host = uri
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(uri)
        .split('/')
        .next()?
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or_else(|| {
            uri.split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or(uri)
                .split('/')
                .next()
                .unwrap_or(uri)
        })
        .split(':')
        .next()?
        .trim();

    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

fn locality_hint(local: bool) -> &'static str {
    if local { "Local" } else { "Remote" }
}

/// The world's single `process` entry, dispatching the SDK's notification
/// command enum.
///
/// One arm per operation this plugin exports — and this channel
/// exported three, so `action` is a real operation here rather than the in-band
/// `Unsupported` most channels answer with. Its OAuth handlers are unchanged;
/// only the envelope around them moved.
///
/// A failure in either operation used to be a hard ABI fault: the
/// host saw a string and a generic ABI error, and could not tell a
/// misconfigured channel from a broken one. Both are now typed
/// `PluginResult::Err`, which also means a failed OAuth exchange no longer
/// takes the component instance down with it.
///
/// A configuration failure used to be a hard ABI fault — the host
/// saw a string and a generic ABI error, and could not tell a misconfigured
/// channel from a broken one. It is now a typed `PluginResult::Err`.
async fn handle_notification_command(
    command: PluginNotificationCommand,
) -> PluginNotificationCommandResult {
    match command {
        PluginNotificationCommand::Send(request) => {
            PluginNotificationCommandResult::Send(match send_notification(&request) {
                Ok(response) => PluginResult::Ok(response),
                Err(error) => PluginResult::Err(error),
            })
        }
        // Every action failure is already typed (a bad parameter is
        // `InvalidConfig`, a plex.tv answer carries its code); a transport
        // failure is classified by the PDK.
        PluginNotificationCommand::Action(request) => {
            PluginNotificationCommandResult::Action(match handle_action(&request) {
                Ok(payload) => PluginResult::Ok(PluginActionResponse { payload }),
                Err(error) => PluginResult::Err(request_failure(&error)),
            })
        }
    }
}

/// Rebuild the JSON document the action handlers have always read.
///
/// The old `scryer_notification_action` received one opaque JSON string:
/// the action name alongside a `query` object of parameters. The command
/// envelope splits those into `PluginActionRequest::action` and `::payload`,
/// and the host fills the payload with exactly `{"query": {..}}`. Re-joining
/// them here keeps `action_name`, `action_param` and every handler below
/// byte-for-byte unchanged, so the OAuth flows are not re-derived as part of a
/// transport migration.
fn action_request_value(request: &PluginActionRequest) -> serde_json::Value {
    let mut value = match request.payload.clone() {
        value @ serde_json::Value::Object(_) => value,
        other => serde_json::json!({ "query": other }),
    };
    value["action"] = serde_json::Value::String(request.action.clone());
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_plugin_sdk::{
        PluginNotificationApp, PluginNotificationExternalIds, PluginNotificationFile,
        PluginNotificationTitle,
    };

    #[test]
    fn no_matching_library_section_is_a_setting_to_fix() {
        let error = scryer_plugin_pdk::error::plugin_error_from(&no_matching_sections_error());
        assert_eq!(error.code, PluginErrorCode::InvalidConfig);
        assert!(error.public_message.contains("section IDs"));
    }

    fn request_with_title(facet: &str, path: Option<&str>) -> PluginNotificationRequest {
        PluginNotificationRequest {
            schema_version: 1,
            event_type: NotificationEventType::ImportComplete,
            event_id: None,
            occurred_at: None,
            correlation_id: None,
            actor: None,
            severity: None,
            is_test: false,
            summary_title: "Import complete".to_string(),
            summary_message: "Imported one file.".to_string(),
            app: PluginNotificationApp {
                name: "Scryer".to_string(),
                version: "0.16.1".to_string(),
            },
            title: Some(PluginNotificationTitle {
                id: Some("title-1".to_string()),
                name: "Example".to_string(),
                facet: facet.to_string(),
                year: Some(2024),
                slug: None,
                path: path.map(str::to_string),
                overview: None,
                sort_title: None,
                background_url: None,
                poster_url: None,
                tags: Vec::new(),
                aliases: Vec::new(),
                original_language: None,
                original_country: None,
                external_ids: PluginNotificationExternalIds::default(),
                release_date: None,
                runtime_minutes: None,
                studio: None,
                network: None,
                content_status: None,
            }),
            episode: None,
            episodes: Vec::new(),
            release: None,
            download: None,
            import: None,
            health: None,
            file: None,
            media_files: Vec::new(),
            application_update: None,
            manual_interaction: None,
            media_request: None,
            title_move: None,
            quality_profile_name: None,
        }
    }

    #[test]
    fn normalize_base_url_trims_trailing_slashes() {
        assert_eq!(
            normalize_base_url("  http://plex:32400/  "),
            Some("http://plex:32400".to_string())
        );
        assert_eq!(normalize_base_url("   "), None);
    }

    #[test]
    fn legacy_base_url_builds_from_host_parts() {
        assert_eq!(
            legacy_base_url(false, "plex", 32400, ""),
            "http://plex:32400"
        );
        assert_eq!(
            legacy_base_url(true, "plex", 32400, "/plex/"),
            "https://plex:32400/plex"
        );
    }

    #[test]
    fn select_plex_token_prefers_api_key() {
        assert_eq!(
            select_plex_token(
                Some("api-token".to_string()),
                Some("auth-token".to_string())
            ),
            Some("api-token".to_string())
        );
        assert_eq!(
            select_plex_token(None, Some("auth-token".to_string())),
            Some("auth-token".to_string())
        );
    }

    #[test]
    fn parse_path_mappings_ignores_comments_and_prefers_longest_prefix() {
        let mappings = parse_path_mappings(
            r#"
            # comment
            /data/media => /mnt/plex
            /data/media/anime => /srv/anime
            "#,
        )
        .expect("mappings should parse");

        assert_eq!(mappings.len(), 2);
        assert_eq!(mappings[0].source_prefix, "/data/media/anime");
        assert_eq!(
            map_path_with_mappings(&mappings, "/data/media/anime/Show/E01.mkv"),
            Some("/srv/anime/Show/E01.mkv".to_string())
        );
    }

    #[test]
    fn path_mappings_are_boundary_safe() {
        let mappings =
            parse_path_mappings("/data/media => /mnt/plex").expect("mappings should parse");

        assert_eq!(
            map_path_with_mappings(&mappings, "/data/media/Show/E01.mkv"),
            Some("/mnt/plex/Show/E01.mkv".to_string())
        );
        assert_eq!(
            map_path_with_mappings(&mappings, "/data/media2/E01.mkv"),
            None
        );
    }

    #[test]
    fn path_mappings_support_windows_destinations() {
        let mappings = parse_path_mappings(r"C:\Media => D:\Plex").expect("mappings should parse");

        assert_eq!(
            map_path_with_mappings(&mappings, r"C:\Media\Show\E01.mkv"),
            Some(r"D:\Plex\Show\E01.mkv".to_string())
        );
    }

    #[test]
    fn section_types_follow_arr_facets() {
        let movie = request_with_title("movie", Some("/data/movies/Movie (2024)"));
        let series = request_with_title("series", Some("/data/series/Bluey (2018)"));
        let anime = request_with_title("anime", Some("/data/anime/Example"));
        let mut titleless = request_with_title("movie", None);
        titleless.title = None;

        assert_eq!(section_types_for_request(&movie), vec!["movie"]);
        assert_eq!(section_types_for_request(&series), vec!["show"]);
        assert_eq!(section_types_for_request(&anime), vec!["show", "movie"]);
        assert_eq!(section_types_for_request(&titleless), vec!["show", "movie"]);
    }

    #[test]
    fn parse_plex_sections_filters_movie_and_show_sections() {
        let value = serde_json::json!({
            "MediaContainer": {
                "Directory": [
                    {
                        "key": "1",
                        "type": "show",
                        "Location": [{ "path": "/data/series" }]
                    },
                    {
                        "key": "2",
                        "type": "movie",
                        "Location": [{ "path": "/data/movies" }]
                    },
                    {
                        "key": "3",
                        "type": "artist",
                        "Location": [{ "path": "/data/music" }]
                    }
                ]
            }
        });

        let movie_sections = parse_plex_sections(&value, &["movie"]);
        assert_eq!(movie_sections.len(), 1);
        assert_eq!(movie_sections[0].id, "2");
        assert_eq!(movie_sections[0].locations, vec!["/data/movies"]);

        let show_sections = parse_plex_sections(&value, &["show"]);
        assert_eq!(show_sections.len(), 1);
        assert_eq!(show_sections[0].id, "1");
        assert_eq!(show_sections[0].locations, vec!["/data/series"]);

        let mixed_sections = parse_plex_sections(&value, &["show", "movie"]);
        assert_eq!(mixed_sections.len(), 2);
        assert_eq!(mixed_sections[0].id, "1");
        assert_eq!(mixed_sections[1].id, "2");
    }

    #[test]
    fn update_path_prefers_title_folder_over_primary_file() {
        let request = PluginNotificationRequest {
            schema_version: 1,
            event_type: NotificationEventType::ImportComplete,
            event_id: None,
            occurred_at: None,
            correlation_id: None,
            actor: None,
            severity: None,
            is_test: false,
            summary_title: "Import complete".to_string(),
            summary_message: "Imported one file.".to_string(),
            app: PluginNotificationApp {
                name: "Scryer".to_string(),
                version: "0.16.1".to_string(),
            },
            title: Some(PluginNotificationTitle {
                id: Some("title-1".to_string()),
                name: "Bluey".to_string(),
                facet: "series".to_string(),
                year: Some(2018),
                slug: None,
                path: Some("/data/series/Bluey (2018)".to_string()),
                overview: None,
                sort_title: None,
                background_url: None,
                poster_url: None,
                tags: Vec::new(),
                aliases: Vec::new(),
                original_language: None,
                original_country: None,
                external_ids: PluginNotificationExternalIds::default(),
                release_date: None,
                runtime_minutes: None,
                studio: None,
                network: None,
                content_status: None,
            }),
            episode: None,
            episodes: Vec::new(),
            release: None,
            download: None,
            import: None,
            health: None,
            file: Some(PluginNotificationFile {
                primary_path: Some(
                    "/data/series/Bluey (2018)/Season 01/Bluey (2018) - S01E01 - 720p.mkv"
                        .to_string(),
                ),
                media_updates: Vec::new(),
            }),
            media_files: Vec::new(),
            application_update: None,
            manual_interaction: None,
            media_request: None,
            title_move: None,
            quality_profile_name: None,
        };

        assert_eq!(
            update_path(&request),
            Some("/data/series/Bluey (2018)".to_string())
        );
    }

    #[test]
    fn update_path_falls_back_to_title_folder_without_primary_file() {
        let mut request = PluginNotificationRequest {
            schema_version: 1,
            event_type: NotificationEventType::ImportComplete,
            event_id: None,
            occurred_at: None,
            correlation_id: None,
            actor: None,
            severity: None,
            is_test: false,
            summary_title: "Import complete".to_string(),
            summary_message: "Imported one file.".to_string(),
            app: PluginNotificationApp {
                name: "Scryer".to_string(),
                version: "0.16.1".to_string(),
            },
            title: Some(PluginNotificationTitle {
                id: Some("title-1".to_string()),
                name: "Bluey".to_string(),
                facet: "series".to_string(),
                year: Some(2018),
                slug: None,
                path: Some("/data/series/Bluey (2018)".to_string()),
                overview: None,
                sort_title: None,
                background_url: None,
                poster_url: None,
                tags: Vec::new(),
                aliases: Vec::new(),
                original_language: None,
                original_country: None,
                external_ids: PluginNotificationExternalIds::default(),
                release_date: None,
                runtime_minutes: None,
                studio: None,
                network: None,
                content_status: None,
            }),
            episode: None,
            episodes: Vec::new(),
            release: None,
            download: None,
            import: None,
            health: None,
            file: None,
            media_files: Vec::new(),
            application_update: None,
            manual_interaction: None,
            media_request: None,
            title_move: None,
            quality_profile_name: None,
        };

        assert_eq!(
            update_path(&request),
            Some("/data/series/Bluey (2018)".to_string())
        );

        request.file = Some(PluginNotificationFile {
            primary_path: None,
            media_updates: Vec::new(),
        });

        assert_eq!(
            update_path(&request),
            Some("/data/series/Bluey (2018)".to_string())
        );

        // Every other event still refreshes that one folder, whatever else the
        // request carries.
        request.title_move = Some(PluginNotificationTitleMove {
            source_path: Some("/data/other/Bluey (2018)".to_string()),
            ..PluginNotificationTitleMove::default()
        });
        assert_eq!(
            refresh_paths(&request),
            vec!["/data/series/Bluey (2018)".to_string()]
        );
    }

    #[test]
    fn a_title_move_refreshes_the_new_folder_and_the_old_one() {
        let mut request: PluginNotificationRequest = serde_json::from_value(serde_json::json!({
            "event_type": "title_moved",
            "summary_title": "Title moved",
            "summary_message": "Moved one title.",
            "app": { "name": "Scryer", "version": "test" },
        }))
        .expect("minimal notification request deserializes");
        request.title_move = Some(PluginNotificationTitleMove {
            source_path: Some("/data/series/Example Show".to_string()),
            destination_path: Some("/data/anime/Example Show".to_string()),
            ..PluginNotificationTitleMove::default()
        });

        assert!(should_update_library(&request));
        assert_eq!(
            refresh_paths(&request),
            vec![
                "/data/anime/Example Show".to_string(),
                "/data/series/Example Show".to_string(),
            ]
        );

        // Without the move block and without a title folder there is nothing
        // specific to scan, so the whole matching section is refreshed.
        request.title_move = None;
        assert_eq!(refresh_paths(&request), Vec::<String>::new());
    }

    #[test]
    fn parent_directory_for_refresh_handles_unix_and_windows_paths() {
        assert_eq!(
            parent_directory_for_refresh("/data/series/Show/S01E01.mkv"),
            Some("/data/series/Show".to_string())
        );
        assert_eq!(
            parent_directory_for_refresh(r"C:\Media\Show\S01E01.mkv"),
            Some(r"C:\Media\Show".to_string())
        );
        assert_eq!(
            parent_directory_for_refresh("/S01E01.mkv"),
            Some("/".to_string())
        );
        assert_eq!(parent_directory_for_refresh("S01E01.mkv"), None);
    }

    #[test]
    fn matching_paths_refresh_only_the_matching_folder() {
        let sections = vec![
            PlexSection {
                id: "1".into(),
                locations: vec!["/data/series".into()],
            },
            PlexSection {
                id: "2".into(),
                locations: vec!["/data/other".into()],
            },
        ];
        let path = "/data/series/Example Show/Season 01";
        assert_eq!(
            targets_for_sections(Some(path), &sections),
            vec![PlexRefreshTarget {
                section_id: "1".into(),
                path: Some(path.into()),
            }]
        );
        for path in [
            None,
            Some("/unmatched/Show"),
            Some("/data/series-other/Show"),
        ] {
            assert_eq!(
                targets_for_sections(path, &sections),
                vec![
                    PlexRefreshTarget {
                        section_id: "1".into(),
                        path: None
                    },
                    PlexRefreshTarget {
                        section_id: "2".into(),
                        path: None
                    },
                ]
            );
        }
    }

    #[test]
    fn parse_path_mappings_rejects_relative_paths() {
        let error = parse_path_mappings("relative => /mnt/plex")
            .expect_err("relative paths should be rejected");

        assert!(error.contains("both sides must be absolute paths"));
    }

    #[test]
    fn descriptor_uses_media_server_facade_fields() {
        let fields = config_fields();
        let base_url = fields
            .iter()
            .find(|field| field.key == "base_url")
            .expect("base_url field should exist");
        let host = fields
            .iter()
            .find(|field| field.key == "host")
            .expect("host field should exist");
        let api_key = fields
            .iter()
            .find(|field| field.key == "api_key")
            .expect("api_key field should exist");
        let path_mappings = fields
            .iter()
            .find(|field| field.key == "path_mappings")
            .expect("path_mappings field should exist");

        assert!(base_url.required);
        assert!(!host.required);
        assert!(!api_key.required);
        assert_eq!(path_mappings.field_type, ConfigFieldType::Multiline);
    }
}
