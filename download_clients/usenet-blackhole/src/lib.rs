use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use scryer_plugin_pdk::*;
use scryer_plugin_sdk::current_sdk_constraint;
use scryer_plugin_sdk::{
    ConfigFieldDef, ConfigFieldType, ConfigFolderAccess, DownloadClientCapabilities,
    DownloadClientDescriptor, DownloadControlAction, DownloadInputKind, DownloadIsolationMode,
    DownloadItemState, PluginCompletedDownload, PluginDescriptor, PluginDownloadClientAddResponse,
    PluginDownloadClientControlRequest, PluginDownloadClientMarkImportedRequest,
    PluginDownloadClientStatus, PluginDownloadItem, PluginDownloadOutputKind, PluginErrorCode,
    PluginResult, ProviderDescriptor, SDK_VERSION,
};
use serde::Deserialize;

const WATCH_FOLDER_GRACE_PERIOD: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
struct BlackholeConfig {
    nzb_folder: String,
    watch_folder: String,
}

#[derive(Default, Deserialize)]
struct AddRequest {
    #[serde(default)]
    source: AddSource,
    #[serde(default)]
    release: AddRelease,
}

#[derive(Default, Deserialize)]
struct AddSource {
    #[serde(default)]
    download_url: Option<String>,
    #[serde(default)]
    nzb_bytes_base64: Option<String>,
    #[serde(default)]
    nzb_file_name: Option<String>,
    #[serde(default)]
    source_title: Option<String>,
}

#[derive(Default, Deserialize)]
struct AddRelease {
    #[serde(default)]
    release_title: Option<String>,
}

fn error_result<T>(
    code: impl Into<PluginErrorCode>,
    public_message: impl Into<String>,
) -> PluginResult<T> {
    PluginResult::Err(plugin_error(code, public_message).build())
}

/// A filesystem failure: permission and read-only answers are a folder Scryer
/// cannot write to; anything else is reported as a transient failure. The OS
/// text goes to the debug detail only.
fn io_failure(error: &std::io::Error, public_message: &str) -> Error {
    let code: PluginErrorCode = match error.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
            codes::PATH_NOT_WRITABLE.into()
        }
        _ => PluginErrorCode::Temporary,
    };
    plugin_error(code, public_message).debug(error).into_error()
}

/// A folder Scryer must write into but cannot create or write to.
fn unwritable(error: &std::io::Error, public_message: &str) -> Error {
    plugin_error(codes::PATH_NOT_WRITABLE, public_message)
        .debug(error)
        .into_error()
}

pub fn scryer_describe(_input: String) -> FnResult<String> {
    let descriptor = PluginDescriptor {
        id: "usenet-blackhole".to_string(),
        name: "Usenet Blackhole".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::DownloadClient(DownloadClientDescriptor {
            provider_type: "usenet-blackhole".to_string(),
            provider_aliases: vec!["blackhole-usenet".to_string()],
            config_fields: config_fields(),
            default_base_url: None,
            allowed_hosts: vec![],
            accepted_inputs: vec![DownloadInputKind::Nzb, DownloadInputKind::NzbUrl],
            isolation_modes: vec![DownloadIsolationMode::Directory],
            capabilities: DownloadClientCapabilities {
                // The watch folder only takes NZB files.
                http: None,
                pause: false,
                resume: false,
                remove: true,
                remove_with_data: true,
                mark_imported: false,
                prepare_for_import: false,
                client_status: true,
                queue_priority: false,
                seed_limits: false,
                start_paused: false,
                force_start: false,
                per_download_directory: false,
                host_fs_required: true,
                test_connection: true,
                torrent: None,
                // SDK 3.10 addition. `false` is the SDK's own default and therefore exactly
                // what this client's pre-3.10 descriptor already meant to a 3.10 host;
                // advertising category-scoped feedback would be a behaviour change, not a
                // transport one, so it stays off across the component migration.
                category_scoped_feedback: false,
                // SDK 3.10 addition, and `false` is both the SDK's default and the
                // truth: this client's function table passes
                // `mark_imported_non_destructive: None`, so the bridge has nothing to
                // route a non-destructive handoff to.
                mark_imported_non_destructive: false,
            },
        }),
    };
    Ok(serde_json::to_string(&descriptor)?)
}

pub fn scryer_download_add(input: String) -> FnResult<String> {
    let request: AddRequest = serde_json::from_str(&input)?;
    let config = BlackholeConfig::from_config()?;
    fs::create_dir_all(&config.nzb_folder)
        .map_err(|error| unwritable(&error, "Scryer cannot create the NZB Folder."))?;
    let title = clean_file_name(
        request
            .source
            .nzb_file_name
            .as_deref()
            .map(|value| value.trim_end_matches(".nzb"))
            .or(request.release.release_title.as_deref())
            .or(request.source.source_title.as_deref())
            .unwrap_or("download"),
    );
    let bytes = nzb_payload(&request)?;
    let path = Path::new(&config.nzb_folder).join(format!("{title}.nzb"));
    write_file(&path, &bytes)?;
    let id = path.to_string_lossy().to_string();
    Ok(serde_json::to_string(&PluginResult::Ok(
        PluginDownloadClientAddResponse {
            client_item_id: id,
            info_hash: None,
        },
    ))?)
}

pub fn scryer_download_list_queue(_input: String) -> FnResult<String> {
    let config = BlackholeConfig::from_config()?;
    let items = scan_watch_folder(&config)
        .into_iter()
        .map(|entry| entry_to_item(&config, entry))
        .collect::<Vec<_>>();
    Ok(serde_json::to_string(&PluginResult::Ok(items))?)
}

pub fn scryer_download_list_history(_input: String) -> FnResult<String> {
    scryer_download_list_queue_inner()
}

fn scryer_download_list_queue_inner() -> FnResult<String> {
    let config = BlackholeConfig::from_config()?;
    let items = scan_watch_folder(&config)
        .into_iter()
        .map(|entry| entry_to_item(&config, entry))
        .collect::<Vec<_>>();
    Ok(serde_json::to_string(&PluginResult::Ok(items))?)
}

pub fn scryer_download_list_completed(_input: String) -> FnResult<String> {
    let config = BlackholeConfig::from_config()?;
    let downloads = scan_watch_folder(&config)
        .into_iter()
        .filter(WatchFolderEntry::is_completed)
        .map(entry_to_completed)
        .collect::<Vec<_>>();
    Ok(serde_json::to_string(&PluginResult::Ok(downloads))?)
}

pub fn scryer_download_control(input: String) -> FnResult<String> {
    let config = BlackholeConfig::from_config()?;
    control_download(&config, &input)
}

fn control_download(config: &BlackholeConfig, input: &str) -> FnResult<String> {
    let request: PluginDownloadClientControlRequest = serde_json::from_str(input)?;
    match request.action {
        DownloadControlAction::Remove => {
            if !request.remove_data {
                return Ok(serde_json::to_string(&error_result::<()>(
                    PluginErrorCode::Unsupported,
                    "Blackhole cannot remove a download item without deleting data",
                ))?);
            }
            remove_watch_folder_item(
                &config.watch_folder,
                &config.nzb_folder,
                &request.client_item_id,
            )?;
        }
        DownloadControlAction::Pause
        | DownloadControlAction::Resume
        | DownloadControlAction::ForceStart => {
            return Ok(serde_json::to_string(&error_result::<()>(
                PluginErrorCode::Unsupported,
                "Usenet Blackhole does not support active control actions",
            ))?);
        }
    }
    Ok(serde_json::to_string(&PluginResult::Ok(()))?)
}

pub fn scryer_download_mark_imported(_input: String) -> FnResult<String> {
    let _request: PluginDownloadClientMarkImportedRequest = serde_json::from_str(&_input)?;
    Ok(serde_json::to_string(&PluginResult::Ok(()))?)
}

pub fn scryer_download_status(_input: String) -> FnResult<String> {
    let config = BlackholeConfig::from_config()?;
    Ok(serde_json::to_string(&PluginResult::Ok(
        PluginDownloadClientStatus {
            version: None,
            is_localhost: Some(true),
            remote_output_roots: if config.watch_folder.is_empty() {
                Vec::new()
            } else {
                vec![config.watch_folder]
            },
            removes_completed_downloads: Some(true),
            sorting_mode: Some("watch-folder".to_string()),
            warnings: Vec::new(),
        },
    ))?)
}

pub fn scryer_download_test_connection(_input: String) -> FnResult<String> {
    let config = BlackholeConfig::from_config()?;
    ensure_directory(&config.nzb_folder, "nzb_folder", "NZB Folder")?;
    ensure_directory(&config.watch_folder, "watch_folder", "Watch Folder")?;
    Ok(serde_json::to_string(&PluginResult::Ok("ok".to_string()))?)
}

impl BlackholeConfig {
    fn from_config() -> Result<Self, Error> {
        Ok(Self {
            nzb_folder: config_value("nzb_folder").unwrap_or_default(),
            watch_folder: config_value("watch_folder").unwrap_or_default(),
        })
    }
}

fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        // The host opens this folder to the plugin, read-write.
        ConfigFieldDef {
            folder_access: Some(ConfigFolderAccess::ReadWrite),
            ..field(
                "nzb_folder",
                "NZB Folder",
                ConfigFieldType::Path,
                true,
                None,
                Some("Folder where .nzb files are written."),
            )
        },
        // The host opens this folder to the plugin, read-write.
        ConfigFieldDef {
            folder_access: Some(ConfigFolderAccess::ReadWrite),
            ..field(
                "watch_folder",
                "Watch Folder",
                ConfigFieldType::Path,
                true,
                None,
                Some("Folder scanned for completed downloads."),
            )
        },
    ]
}

fn nzb_payload(request: &AddRequest) -> Result<Vec<u8>, Error> {
    if let Some(raw) = request
        .source
        .nzb_bytes_base64
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        return STANDARD.decode(raw).or_plugin_error(
            PluginErrorCode::Permanent,
            "Scryer sent NZB bytes that could not be decoded.",
        );
    }

    let Some(url) = request
        .source
        .download_url
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    else {
        return Err(plugin_error(
            PluginErrorCode::Permanent,
            "Usenet Blackhole requires an NZB payload or NZB URL",
        )
        .into_error());
    };
    get_external_bytes(url)
}

/// The media type a `Content-Type` header names, or that it names none: the
/// header is the server's text, so nothing else of it is repeated.
fn described_content_type(header: Option<&str>) -> String {
    let Some(header) = header else {
        return "no content type".to_string();
    };
    let media_type = header.split(';').next().unwrap_or_default().trim();
    let readable = media_type.len() <= 64
        && media_type.split('/').count() == 2
        && media_type.split('/').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "!#$&-^_.+".contains(c))
        });
    if readable {
        format!("content type {media_type}")
    } else {
        "unreadable content type".to_string()
    }
}

fn get_external_bytes(url: &str) -> Result<Vec<u8>, Error> {
    let request = HttpRequest::new(url)
        .with_method("GET")
        .with_header("User-Agent", "scryer-usenet-blackhole-plugin/0.1");
    let response = http::request::<Vec<u8>>(&request, None)
        .map_err(|error| error.context("NZB URL request failed"))?;
    let status = response.status_code();
    let body = response.body();
    let header = |name: &str| {
        response
            .headers()
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    check_http_status(status, header("retry-after")).map_err(|error| {
        error.context(format!(
            "NZB URL returned HTTP {status}, {}, {} bytes",
            described_content_type(header("content-type")),
            body.len()
        ))
    })?;
    if body.is_empty() {
        return Err(plugin_error(
            codes::INVALID_RESPONSE,
            "The NZB URL returned an empty file.",
        )
        .into_error());
    }
    Ok(body)
}

fn write_file(path: &Path, content: &[u8]) -> Result<(), Error> {
    let mut file = fs::File::create(path)
        .map_err(|error| unwritable(&error, "Scryer cannot write to the NZB Folder."))?;
    file.write_all(content)
        .map_err(|error| unwritable(&error, "Scryer cannot write to the NZB Folder."))
}

#[derive(Clone)]
struct WatchFolderEntry {
    path: PathBuf,
    remaining_grace_seconds: Option<i64>,
}

impl WatchFolderEntry {
    fn is_completed(&self) -> bool {
        self.remaining_grace_seconds.is_none()
    }
}

fn scan_watch_folder(config: &BlackholeConfig) -> Vec<WatchFolderEntry> {
    let Ok(entries) = fs::read_dir(&config.watch_folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| !is_drop_folder(path, &config.nzb_folder))
        .filter(|path| is_watch_folder_download_path(path))
        .map(|path| WatchFolderEntry {
            remaining_grace_seconds: remaining_grace_seconds(&path),
            path,
        })
        .collect()
}

fn is_watch_folder_download_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
        return false;
    };
    if is_special_folder_name(name) {
        return false;
    }

    if path.is_dir() {
        return true;
    }

    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(is_video_extension)
}

fn is_special_folder_name(name: &str) -> bool {
    matches!(name, ".AppleDouble" | "@eaDir" | "lost+found")
        || name.starts_with('.')
        || name.ends_with(".partial")
}

fn is_video_extension(extension: &str) -> bool {
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "avi"
            | "divx"
            | "m2ts"
            | "m4v"
            | "mkv"
            | "mov"
            | "mp4"
            | "mpeg"
            | "mpg"
            | "ts"
            | "vob"
            | "webm"
            | "wmv"
    )
}

fn entry_to_item(_config: &BlackholeConfig, entry: WatchFolderEntry) -> PluginDownloadItem {
    let completed = entry.is_completed();
    let remaining_grace_seconds = entry.remaining_grace_seconds;
    let path = entry.path;
    let id = path.to_string_lossy().to_string();
    let title = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_string();
    let size = path_size(&path);
    let state = if completed {
        DownloadItemState::Completed
    } else {
        DownloadItemState::Downloading
    };
    PluginDownloadItem {
        client_item_id: id.clone(),
        download_id: None,
        info_hash: None,
        title,
        state,
        message: None,
        category: Some("scryer".to_string()),
        remote_output_path: Some(id.clone()),
        torrent: None,
        total_size_bytes: Some(size),
        remaining_size_bytes: remaining_grace_seconds.map(|_| size).or(Some(0)),
        eta_seconds: remaining_grace_seconds.or(Some(0)),
        progress_percent: if completed { Some(100) } else { None },
        can_move_files: Some(true),
        can_remove: Some(true),
        removed: Some(false),
        raw_state: Some(if completed {
            "completed".to_string()
        } else {
            "waiting-for-stable-watch-folder-entry".to_string()
        }),
        completed_at: None,
        // A blackhole hands the file to another client and never learns when it was added.
        added_at: None,
        http: None,
    }
}

fn entry_to_completed(entry: WatchFolderEntry) -> PluginCompletedDownload {
    let path = entry.path;
    let id = path.to_string_lossy().to_string();
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_string();
    PluginCompletedDownload {
        client_item_id: id.clone(),
        download_id: None,
        info_hash: None,
        name,
        dest_dir: id.clone(),
        category: Some("scryer".to_string()),
        output_kind: Some(if path.is_file() {
            PluginDownloadOutputKind::File
        } else {
            PluginDownloadOutputKind::Directory
        }),
        content_paths: vec![id],
        size_bytes: Some(path_size(&path)),
        completed_at: None,
        parameters: Vec::new(),
        subtitle_paths: Vec::new(),
        release_name: None,
    }
}

fn path_size(path: &Path) -> i64 {
    if path.is_file() {
        return path
            .metadata()
            .map(|meta| meta.len() as i64)
            .unwrap_or_default();
    }

    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| path_size(&entry.path()))
        .sum()
}

fn remaining_grace_seconds(path: &Path) -> Option<i64> {
    let modified = latest_modified(path)?;
    let age = SystemTime::now()
        .duration_since(modified)
        .unwrap_or(Duration::ZERO);
    let remaining = WATCH_FOLDER_GRACE_PERIOD.saturating_sub(age);
    (remaining > Duration::ZERO).then(|| remaining.as_secs().max(1) as i64)
}

fn latest_modified(path: &Path) -> Option<SystemTime> {
    let metadata = fs::metadata(path).ok()?;
    let mut latest = metadata.modified().ok();
    if metadata.is_dir()
        && let Ok(entries) = fs::read_dir(path)
    {
        for entry in entries.flatten() {
            if let Some(child_modified) = latest_modified(&entry.path()) {
                latest = match latest {
                    Some(current) if current >= child_modified => Some(current),
                    _ => Some(child_modified),
                };
            }
        }
    }
    latest
}

/// Delete one item of the watch folder, and nothing else.
///
/// The id must name a direct child of the configured Watch Folder: an absolute
/// path whose parent is that folder and whose last part is an ordinary name
/// the listing would report. A relative path, a `..` or `.` part, the Watch
/// Folder itself, the NZB Folder when it sits inside the Watch Folder,
/// anything in the NZB Folder or elsewhere, and hidden or partial entries
/// delete nothing. A symbolic link is removed as a link; what it points at is
/// left alone. An item that is already gone counts as removed.
fn remove_watch_folder_item(
    watch_folder: &str,
    drop_folder: &str,
    client_item_id: &str,
) -> Result<(), Error> {
    let item = watch_folder_item_path(watch_folder, drop_folder, client_item_id)?;
    let metadata = match fs::symlink_metadata(&item) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_failure(&error, "Scryer could not remove the download.")),
    };
    let removed = if metadata.is_dir() {
        fs::remove_dir_all(&item)
    } else {
        fs::remove_file(&item)
    };
    removed.map_err(|error| io_failure(&error, "Scryer could not remove the download."))
}

/// The path of the watch-folder item an id names, or a refusal when the id is
/// not exactly one item of the Watch Folder. Purely lexical: no filesystem
/// call.
fn watch_folder_item_path(
    watch_folder: &str,
    drop_folder: &str,
    client_item_id: &str,
) -> Result<PathBuf, Error> {
    let watch_folder = watch_folder.trim();
    if watch_folder.is_empty() {
        return Err(plugin_error(
            PluginErrorCode::InvalidConfig,
            "watch_folder: Watch Folder is required.",
        )
        .into_error());
    }
    let not_an_item = || {
        plugin_error(
            PluginErrorCode::Permanent,
            "The download is not an item of the Watch Folder.",
        )
        .into_error()
    };
    let watch = Path::new(watch_folder);
    if !is_plain_absolute(watch_folder) || !is_plain_absolute(client_item_id) {
        return Err(not_an_item());
    }
    let item = Path::new(client_item_id);
    let mut parts = item.components().collect::<Vec<_>>();
    let Some(Component::Normal(name)) = parts.pop() else {
        return Err(not_an_item());
    };
    let Some(name) = name.to_str() else {
        return Err(not_an_item());
    };
    if is_special_folder_name(name) || !parts.iter().copied().eq(watch.components()) {
        return Err(not_an_item());
    }
    let item = watch.join(name);
    if is_drop_folder(&item, drop_folder) {
        return Err(not_an_item());
    }
    Ok(item)
}

/// An absolute path with no `.` or `..` part, as written: `components()`
/// quietly drops a `.` after the first part, so the parts are read raw.
fn is_plain_absolute(path: &str) -> bool {
    Path::new(path).is_absolute()
        && !path
            .split(std::path::is_separator)
            .any(|part| part == "." || part == "..")
}

/// Whether `path` is the NZB Folder, compared part by part so repeated or
/// trailing separators and `..` in the setting do not hide it. Lexical only.
fn is_drop_folder(path: &Path, drop_folder: &str) -> bool {
    let drop_folder = drop_folder.trim();
    if drop_folder.is_empty() {
        return false;
    }
    let mut drop = PathBuf::new();
    for part in Path::new(drop_folder).components() {
        match part {
            Component::ParentDir => {
                drop.pop();
            }
            Component::CurDir => {}
            other => drop.push(other),
        }
    }
    path.components().eq(drop.components())
}

fn ensure_directory(path: &str, key: &str, label: &str) -> Result<(), Error> {
    if path.trim().is_empty() {
        return Err(plugin_error(
            PluginErrorCode::InvalidConfig,
            format!("{key}: {label} is required."),
        )
        .into_error());
    }
    let metadata = fs::metadata(path).map_err(|error| {
        plugin_error(
            codes::PATH_NOT_WRITABLE,
            format!("{key}: Scryer cannot access the {label}."),
        )
        .debug(error)
        .into_error()
    })?;
    if !metadata.is_dir() {
        return Err(plugin_error(
            PluginErrorCode::InvalidConfig,
            format!("{key}: {label} is not a directory."),
        )
        .into_error());
    }
    Ok(())
}

fn clean_file_name(value: &str) -> String {
    let cleaned = value
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => ch,
        })
        .collect::<String>()
        .trim()
        .trim_matches('.')
        .to_string();
    if cleaned.is_empty() {
        "download".to_string()
    } else {
        cleaned
    }
}

fn config_value(key: &str) -> Option<String> {
    config::get(key)
        .ok()
        .flatten()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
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

// ---------------------------------------------------------------------------
// `scryer:download-client/download-client@1.0.0`
// ---------------------------------------------------------------------------
//
// Transport only. Every operation above is untouched — the same URLs, headers,
// status rules and plugin state. What changed is how the host reaches them: a
// `process` export carrying the very command envelope the Preview 1 runner
// already moved over stdin/stdout, instead of a `main` reading stdin.
//
// The function table is the single source of truth for both exports, so
// `describe` and `process` cannot drift apart, and the operation semantics —
// merged failed history, scoped listings, non-destructive mark-imported — stay
// in the PDK bridge where every client shares them.

wit_bindgen::generate!({
    // Fully qualified: `path` resolves two packages, so a bare world name is
    // ambiguous even though only one of them declares a world.
    world: "scryer:download-client/download-client@1.0.0",
    // The shared `scryer:host` package is listed first so the family package's
    // `import scryer:host/services@1.0.0` resolves against it.
    path: ["../../pdk/scryer-plugin-pdk/wit/host-v1.0.0", "../../pdk/scryer-plugin-pdk/wit/download-client-v1.0.0"],
    // The host package is its own WIT package, so wit-bindgen asks explicitly
    // whether to generate for it. Yes: the PDK holds only a `fn` pointer and
    // the entry macro binds it to this module's
    // `scryer::host::services::host-call`.
    generate_all,
});

fn functions() -> LegacyDownloadClientFunctions {
    LegacyDownloadClientFunctions {
        describe: scryer_describe,
        add: scryer_download_add,
        list_queue: scryer_download_list_queue,
        list_history: scryer_download_list_history,
        list_completed: scryer_download_list_completed,
        list_recent_completed: None,
        control: scryer_download_control,
        mark_imported: scryer_download_mark_imported,
        mark_imported_non_destructive: None,
        status: scryer_download_status,
        test_connection: scryer_download_test_connection,
    }
}

fn build_descriptor() -> PluginDescriptor {
    legacy_download_client_descriptor(&functions())
}

fn handle_download_client_command(
    command: PluginDownloadClientCommand,
) -> PluginDownloadClientCommandResult {
    bridge_download_client_command(&functions(), command)
}

scryer_plugin_pdk::scryer_download_client_component_main!(
    descriptor = build_descriptor,
    handler = handle_download_client_command,
);

#[cfg(test)]
mod tests {
    use super::*;

    /// The descriptor the host reads asks for read-write access to the
    /// drop folder and the Watch Folder, and for nothing else.
    #[test]
    fn a_content_type_is_named_only_when_it_reads_as_one() {
        for (header, expected) in [
            (None, "no content type"),
            (Some("text/html; charset=utf-8"), "content type text/html"),
            (Some("synthetic-secret"), "unreadable content type"),
            (Some("text/<b>"), "unreadable content type"),
        ] {
            assert_eq!(
                crate::described_content_type(header),
                expected,
                "{header:?}"
            );
        }
    }

    #[test]
    fn the_descriptor_asks_for_exactly_its_two_folders() {
        let descriptor = serde_json::to_value(build_descriptor()).unwrap();
        assert_eq!(descriptor["provider"]["kind"], "download_client");
        let fields = descriptor["provider"]["config_fields"]
            .as_array()
            .expect("the descriptor lists its settings");
        let asking = fields
            .iter()
            .filter_map(|field| {
                field
                    .get("folder_access")
                    .map(|access| (field["key"].as_str().unwrap(), access.as_str().unwrap()))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            asking,
            vec![("nzb_folder", "read_write"), ("watch_folder", "read_write")]
        );
        for (key, _) in &asking {
            let field = fields.iter().find(|field| field["key"] == *key).unwrap();
            assert_eq!(field["field_type"], "path", "{key}");
        }
    }

    /// Hosts on an SDK older than the one that opens folders are not offered
    /// this build: it would load there but reach neither folder. Scryer 0.24.0
    /// has that SDK version without opening folders; `min_scryer_version`
    /// keeps the build from it.
    #[test]
    fn the_descriptor_requires_the_sdk_that_opens_folders() {
        let descriptor = build_descriptor();
        assert_eq!(descriptor.sdk_version, "3.22.0");
        assert!(
            descriptor.sdk_constraint.starts_with(">=3.22"),
            "{}",
            descriptor.sdk_constraint
        );
    }

    fn report(error: &Error) -> PluginError {
        scryer_plugin_pdk::error::plugin_error_from(error)
    }

    #[test]
    fn a_missing_folder_setting_is_invalid_config_naming_the_key() {
        let failure = report(&ensure_directory("  ", "nzb_folder", "NZB Folder").unwrap_err());
        assert_eq!(failure.code, PluginErrorCode::InvalidConfig);
        assert!(failure.public_message.starts_with("nzb_folder:"));
    }

    #[test]
    fn a_folder_scryer_cannot_reach_or_write_is_path_not_writable() {
        let missing = "/nonexistent-scryer-fixture/blackhole";
        let failure = report(&ensure_directory(missing, "nzb_folder", "NZB Folder").unwrap_err());
        assert_eq!(
            failure.code,
            PluginErrorCode::from(codes::PATH_NOT_WRITABLE)
        );
        assert!(!failure.public_message.contains(missing));

        let write = report(
            &write_file(
                Path::new("/nonexistent-scryer-fixture/blackhole/Fixture.Release"),
                b"x",
            )
            .unwrap_err(),
        );
        assert_eq!(write.code, PluginErrorCode::from(codes::PATH_NOT_WRITABLE));
        assert!(!write.public_message.contains("nonexistent"));
    }

    /// A synthetic blackhole under the system temp folder: a NZB Folder, a
    /// Watch Folder holding two items, and a file beside both folders.
    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "scryer-usenet-blackhole-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(root.join("drop")).unwrap();
            fs::create_dir_all(root.join("watch/Fixture.Show.S01E01/Subs")).unwrap();
            fs::write(root.join("watch/Fixture.Show.S01E01/episode.mkv"), b"a").unwrap();
            fs::write(root.join("watch/Fixture.Show.S01E01/Subs/en.srt"), b"b").unwrap();
            fs::write(root.join("watch/Fixture.Movie.2001.mkv"), b"c").unwrap();
            fs::write(root.join("watch/.hidden-entry"), b"d").unwrap();
            fs::write(root.join("drop/Fixture.Movie.2001.nzb"), b"e").unwrap();
            fs::write(root.join("beside.txt"), b"f").unwrap();
            Self { root }
        }

        fn watch(&self) -> String {
            self.path("watch").to_string_lossy().into_owned()
        }

        fn drop(&self) -> String {
            self.path("drop").to_string_lossy().into_owned()
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.root.join(relative)
        }

        fn id(&self, relative: &str) -> String {
            self.path(relative).to_string_lossy().into_owned()
        }

        /// Every fixture file except the ones listed, so a test proves what
        /// survived as well as what went.
        fn assert_intact_except(&self, removed: &[&str]) {
            for relative in [
                "drop/Fixture.Movie.2001.nzb",
                "watch/Fixture.Show.S01E01/episode.mkv",
                "watch/Fixture.Show.S01E01/Subs/en.srt",
                "watch/Fixture.Movie.2001.mkv",
                "watch/.hidden-entry",
                "beside.txt",
            ] {
                let expected = !removed.iter().any(|gone| relative.starts_with(gone));
                assert_eq!(
                    self.path(relative).exists(),
                    expected,
                    "{relative} should {}",
                    if expected { "survive" } else { "be removed" }
                );
            }
            assert!(self.path("watch").is_dir(), "the Watch Folder survives");
            assert!(self.path("drop").is_dir(), "the NZB Folder survives");
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn remove_request(client_item_id: &str) -> String {
        serde_json::json!({
            "client_item_id": client_item_id,
            "action": "remove",
            "remove_data": true,
        })
        .to_string()
    }

    #[test]
    fn removing_an_item_deletes_that_item_and_leaves_its_neighbours() {
        let fixture = Fixture::new("own-items");

        remove_watch_folder_item(
            &fixture.watch(),
            &fixture.drop(),
            &fixture.id("watch/Fixture.Show.S01E01"),
        )
        .expect("a folder item is removed");
        fixture.assert_intact_except(&["watch/Fixture.Show.S01E01"]);

        remove_watch_folder_item(
            &fixture.watch(),
            &fixture.drop(),
            &fixture.id("watch/Fixture.Movie.2001.mkv"),
        )
        .expect("a file item is removed");
        fixture
            .assert_intact_except(&["watch/Fixture.Show.S01E01", "watch/Fixture.Movie.2001.mkv"]);
    }

    #[test]
    fn a_trailing_separator_on_the_watch_folder_still_names_the_same_items() {
        let fixture = Fixture::new("trailing-separator");
        let watch = format!("{}/", fixture.watch());

        remove_watch_folder_item(
            &watch,
            &fixture.drop(),
            &fixture.id("watch/Fixture.Movie.2001.mkv"),
        )
        .expect("the item is removed");
        fixture.assert_intact_except(&["watch/Fixture.Movie.2001.mkv"]);
    }

    #[test]
    fn an_id_that_is_not_one_item_of_the_watch_folder_removes_nothing() {
        let fixture = Fixture::new("not-an-item");
        let watch = fixture.watch();
        let refused = [
            // The Watch Folder itself.
            watch.clone(),
            format!("{watch}/"),
            // The NZB Folder and what it holds.
            fixture.id("drop"),
            fixture.id("drop/Fixture.Movie.2001.nzb"),
            // Traversal out of the Watch Folder.
            format!("{watch}/../drop/Fixture.Movie.2001.nzb"),
            format!("{watch}/Fixture.Show.S01E01/../../beside.txt"),
            format!("{watch}/.."),
            // Something inside an item rather than the item.
            fixture.id("watch/Fixture.Show.S01E01/episode.mkv"),
            fixture.id("watch/Fixture.Show.S01E01/Subs"),
            // A parent of the Watch Folder, and a file beside it.
            fixture.root.to_string_lossy().into_owned(),
            fixture.id("beside.txt"),
            // Relative ids, and an entry the listing never reports.
            "Fixture.Movie.2001.mkv".to_string(),
            "watch/Fixture.Movie.2001.mkv".to_string(),
            fixture.id("watch/.hidden-entry"),
            String::new(),
            "/".to_string(),
        ];
        for id in refused {
            let failure = report(
                &remove_watch_folder_item(&watch, &fixture.drop(), &id)
                    .expect_err(&format!("{id:?} must be refused")),
            );
            assert_eq!(failure.code, PluginErrorCode::Permanent, "{id:?}");
            fixture.assert_intact_except(&[]);
        }
    }

    /// Removal is idempotent: an item that is already gone counts as removed,
    /// and nothing else is touched.
    #[test]
    fn an_item_that_is_already_gone_counts_as_removed() {
        let fixture = Fixture::new("names-nothing");

        remove_watch_folder_item(
            &fixture.watch(),
            &fixture.drop(),
            &fixture.id("watch/Fixture.Gone"),
        )
        .expect("a gone item is already removed");

        fixture.assert_intact_except(&[]);
    }

    /// A Watch Folder setting with a `.` or `..` part removes nothing, even for
    /// an id spelled with the same parts.
    #[test]
    fn a_watch_folder_with_dot_parts_removes_nothing() {
        let fixture = Fixture::new("dotted-watch");
        for watch in [
            format!("{}/../watch", fixture.watch()),
            format!("{}/./", fixture.watch()),
        ] {
            let id = format!("{watch}/Fixture.Movie.2001.mkv");
            let failure = report(
                &remove_watch_folder_item(&watch, &fixture.drop(), &id)
                    .expect_err(&format!("{watch:?} must be refused")),
            );
            assert_eq!(failure.code, PluginErrorCode::Permanent, "{watch:?}");
            fixture.assert_intact_except(&[]);
        }
        let failure = report(
            &remove_watch_folder_item(
                &fixture.watch(),
                &fixture.drop(),
                &format!("{}/./Fixture.Movie.2001.mkv", fixture.watch()),
            )
            .expect_err("a `.` part in the id is refused"),
        );
        assert_eq!(failure.code, PluginErrorCode::Permanent);
        fixture.assert_intact_except(&[]);
    }

    /// A drop folder kept inside the Watch Folder is neither listed nor
    /// removable, in any spelling, and what it holds survives.
    #[test]
    fn a_drop_folder_inside_the_watch_folder_is_not_an_item() {
        let fixture = Fixture::new("nested-drop");
        let nested = fixture.path("watch/Fixture.Drop");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("Fixture.Queued.nzb"), b"q").unwrap();
        let nested_id = nested.to_string_lossy().into_owned();
        let mut config = BlackholeConfig {
            nzb_folder: String::new(),
            watch_folder: fixture.watch(),
        };

        for drop in [
            nested_id.clone(),
            format!("{nested_id}/"),
            format!("{}//Fixture.Drop", fixture.watch()),
            format!("{}/../watch/Fixture.Drop", fixture.watch()),
        ] {
            config.nzb_folder = drop.clone();
            let listed = scan_watch_folder(&config)
                .into_iter()
                .map(|entry| entry.path)
                .collect::<Vec<_>>();
            assert!(!listed.contains(&nested), "{drop:?} must not be listed");
            assert!(
                listed.contains(&fixture.path("watch/Fixture.Movie.2001.mkv")),
                "the real items are still listed"
            );

            for id in [nested_id.clone(), format!("{nested_id}/")] {
                let failure = report(
                    &remove_watch_folder_item(&fixture.watch(), &drop, &id)
                        .expect_err(&format!("{id:?} with drop {drop:?} must be refused")),
                );
                assert_eq!(failure.code, PluginErrorCode::Permanent);
            }
            assert!(nested.join("Fixture.Queued.nzb").exists());
            fixture.assert_intact_except(&[]);
        }
    }

    /// When the Watch Folder is also the drop folder, a queued file is only
    /// removed by its own exact id, and removing an item leaves it alone.
    #[test]
    fn in_a_shared_folder_a_queued_file_goes_only_by_its_own_id() {
        let fixture = Fixture::new("shared-folder");
        let queued = fixture.path("watch/Fixture.Queued.nzb");
        fs::write(&queued, b"q").unwrap();
        let shared = fixture.watch();

        remove_watch_folder_item(
            &shared,
            &shared,
            &fixture.id("watch/Fixture.Movie.2001.mkv"),
        )
        .expect("the item is removed");
        assert!(queued.exists(), "the queued file stays");
        fixture.assert_intact_except(&["watch/Fixture.Movie.2001.mkv"]);

        remove_watch_folder_item(&shared, &shared, &queued.to_string_lossy())
            .expect("the queued file goes by its own id");
        assert!(!queued.exists());
        fixture.assert_intact_except(&["watch/Fixture.Movie.2001.mkv"]);
    }

    #[test]
    fn without_a_watch_folder_nothing_is_removed() {
        let fixture = Fixture::new("no-watch-folder");

        let failure = report(
            &remove_watch_folder_item(
                "  ",
                &fixture.drop(),
                &fixture.id("watch/Fixture.Movie.2001.mkv"),
            )
            .unwrap_err(),
        );

        assert_eq!(failure.code, PluginErrorCode::InvalidConfig);
        fixture.assert_intact_except(&[]);
    }

    #[test]
    fn removal_through_the_control_operation_deletes_only_that_item() {
        let fixture = Fixture::new("control");
        let config = BlackholeConfig {
            nzb_folder: fixture.id("drop"),
            watch_folder: fixture.watch(),
        };

        let response = control_download(
            &config,
            &remove_request(&fixture.id("watch/Fixture.Movie.2001.mkv")),
        )
        .expect("removal succeeds");

        assert!(matches!(
            serde_json::from_str::<PluginResult<()>>(&response).unwrap(),
            PluginResult::Ok(())
        ));
        fixture.assert_intact_except(&["watch/Fixture.Movie.2001.mkv"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_item_is_removed_as_a_link_and_its_target_survives() {
        let fixture = Fixture::new("linked-item");
        let link = fixture.path("watch/Fixture.Linked");
        std::os::unix::fs::symlink(fixture.path("drop"), &link).unwrap();

        remove_watch_folder_item(
            &fixture.watch(),
            &fixture.drop(),
            &fixture.id("watch/Fixture.Linked"),
        )
        .expect("the link is removed");

        assert!(fs::symlink_metadata(&link).is_err(), "the link is gone");
        fixture.assert_intact_except(&[]);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_removal_reports_the_failure_and_leaves_the_neighbours() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new("failed-removal");
        let locked = fixture.path("watch/Fixture.Show.S01E01/Subs");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();

        // Permissions do not stop a superuser. When this process can still
        // write into the locked folder, the failure cannot be staged here.
        if fs::write(locked.join("Fixture.Probe"), b"p").is_ok() {
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
            eprintln!("skipped: permissions do not stop this process from writing");
            return;
        }
        let outcome = remove_watch_folder_item(
            &fixture.watch(),
            &fixture.drop(),
            &fixture.id("watch/Fixture.Show.S01E01"),
        );
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();

        let failure = report(&outcome.expect_err("a locked folder cannot be emptied"));
        assert_eq!(
            failure.code,
            PluginErrorCode::from(codes::PATH_NOT_WRITABLE)
        );
        assert!(
            fixture
                .path("watch/Fixture.Show.S01E01/Subs/en.srt")
                .exists(),
            "the locked part of the item stays"
        );
        for neighbour in [
            "drop/Fixture.Movie.2001.nzb",
            "watch/Fixture.Movie.2001.mkv",
            "watch/.hidden-entry",
            "beside.txt",
        ] {
            assert!(fixture.path(neighbour).exists(), "{neighbour} survives");
        }
    }
}
