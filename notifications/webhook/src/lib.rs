//! Generic webhook notifications, as a WASI Preview 2 component.
//!
//! The plugin implements `scryer:notification/notification@1.1.0`: two exports
//! carrying UTF-8 JSON (`describe` returns a `PluginDescriptor`, `process`
//! exchanges a `PluginCommandRequest` for a `PluginCommandResponse`), plus the
//! shared `scryer:host/services@1.0.0` import that carries config and HTTP.
//!
//! One notification is one request: the settings are read and checked, the body
//! is written, the request is sent and its answer becomes a typed outcome. A
//! test notification takes the same path.

mod body;
mod config;
mod delivery;
mod descriptor;
mod encode;
mod placeholder;

use scryer_plugin_pdk::error::plugin_error_from;
use scryer_plugin_pdk::sdk::command::{PluginNotificationCommand, PluginNotificationCommandResult};
use scryer_plugin_pdk::{HttpRequest, http, plugin_error};
use scryer_plugin_sdk::{
    PluginError, PluginErrorCode, PluginNotificationRequest, PluginNotificationResponse,
    PluginResult,
};

use crate::config::{Choice, Settings};
use crate::descriptor::build_descriptor;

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

const PROVIDER_TYPE: &str = "webhook";

/// The world's single `process` entry, dispatching the SDK's notification
/// command enum.
///
/// The descriptor advertises no action, so the host does not route one here;
/// the arm answers **in-band** with `Unsupported` rather than trapping. A trap
/// under a component costs the whole instance and replaces the plugin's own
/// diagnosis with a generic ABI failure.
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
        PluginNotificationCommand::Action(_) => {
            PluginNotificationCommandResult::Action(PluginResult::Err(
                plugin_error(
                    PluginErrorCode::Unsupported,
                    format!("{PROVIDER_TYPE} does not implement notification actions"),
                )
                .build(),
            ))
        }
    }
}

fn send_notification(
    notification: &PluginNotificationRequest,
) -> Result<PluginNotificationResponse, PluginError> {
    let settings = Settings::read(|setting| {
        scryer_plugin_pdk::config::get(setting.key()).map_err(|error| plugin_error_from(&error))
    })?;
    let body = body::build(
        notification,
        settings.content_type,
        settings.template.as_ref(),
    )
    .map_err(delivery::unwritable)?;

    let mut request = HttpRequest::new(&settings.url).with_method(settings.method.value());
    request.headers = settings.headers;
    let response =
        http::request(&request, Some(body)).map_err(|error| delivery::unanswered(&error))?;
    if !settings.accepted.contains(response.status_code()) {
        return Err(delivery::refused(&response));
    }

    let warnings = if settings.credentials_in_url {
        vec![
            "the webhook URL contains a username or password; use the authentication settings"
                .to_string(),
        ]
    } else {
        Vec::new()
    };
    Ok(PluginNotificationResponse {
        success: true,
        error: None,
        delivery_id: None,
        provider_status: None,
        retry_after_seconds: None,
        warnings,
        target_results: Vec::new(),
    })
}
