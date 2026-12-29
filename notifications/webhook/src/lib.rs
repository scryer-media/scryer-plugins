//! Generic webhook notifications, as a WASI Preview 2 component.
//!
//! The plugin implements `scryer:notification/notification@1.1.0`: two exports
//! carrying UTF-8 JSON (`describe` returns a `PluginDescriptor`, `process`
//! exchanges a `PluginCommandRequest` for a `PluginCommandResponse`), plus the
//! shared `scryer:host/services@1.0.0` import that carries config and HTTP.
//!
//! One notification is one request: the settings are read and checked, the body
//! is written and signed if there is a signing secret, the request is sent and
//! its answer becomes a typed outcome. A test notification takes the same path.

mod body;
mod config;
mod delivery;
mod descriptor;
mod encode;
mod placeholder;
mod signing;

use scryer_plugin_pdk::error::plugin_error_from;
use scryer_plugin_pdk::sdk::command::{PluginNotificationCommand, PluginNotificationCommandResult};
use scryer_plugin_pdk::{HttpRequest, http, plugin_error};
use scryer_plugin_sdk::{
    PluginError, PluginErrorCode, PluginNotificationRequest, PluginNotificationResponse,
    PluginResult,
};

use crate::config::{Choice, Settings};
use crate::descriptor::build_descriptor;
use crate::signing::ClockBeforeEpoch;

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
    let (request, body) = request_for(notification, &settings, signing::unix_seconds)?;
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

/// The request for `notification` and its body. The clock is read only when
/// the request is signed.
fn request_for(
    notification: &PluginNotificationRequest,
    settings: &Settings,
    unix_seconds: impl FnOnce() -> Result<u64, ClockBeforeEpoch>,
) -> Result<(HttpRequest, String), PluginError> {
    let body = body::build(
        notification,
        settings.content_type,
        settings.template.as_ref(),
    )
    .map_err(delivery::unwritable)?;

    let mut request = HttpRequest::new(&settings.url).with_method(settings.method.value());
    request.headers = settings.headers.clone();
    if let Some(key) = &settings.signing_key {
        key.add_headers(
            &mut request.headers,
            notification.event_id.as_deref(),
            unix_seconds().map_err(delivery::undated)?,
            body.as_bytes(),
        );
    }
    Ok((request, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigIssue, Setting};

    const TIMESTAMP: u64 = 1_777_464_000;

    fn settings(values: &[(Setting, &str)]) -> Settings {
        let read = Settings::read(|setting| -> Result<Option<String>, ConfigIssue> {
            Ok(match setting {
                Setting::WebhookUrl => Some("https://hooks.example.invalid/scryer".to_string()),
                _ => values
                    .iter()
                    .find(|(known, _)| *known == setting)
                    .map(|(_, value)| value.to_string()),
            })
        });
        match read {
            Ok(settings) => settings,
            Err(issue) => panic!("refused: {issue}"),
        }
    }

    fn notification() -> PluginNotificationRequest {
        serde_json::from_value(serde_json::json!({
            "event_type": "test",
            "event_id": "evt-1",
            "is_test": true,
            "summary_title": "Test Notification",
            "summary_message": "This is a test.",
            "title": {"name": "Example Show", "facet": "tv", "year": 2026},
            "app": {"name": "Scryer", "version": "test"},
        }))
        .expect("a notification request")
    }

    fn request(
        settings: &Settings,
        timestamp: Result<u64, ClockBeforeEpoch>,
    ) -> Result<(HttpRequest, String), PluginError> {
        request_for(&notification(), settings, || timestamp)
    }

    #[test]
    fn the_signature_covers_the_body_as_it_is_sent() {
        for (content_type, template, body, signature) in [
            (
                "application/x-www-form-urlencoded",
                "headline={{summary_title}}\nyear={{title_year}}",
                "headline=Test+Notification&year=2026",
                "v1,N36E81wLH1NDjQxVcJ2rgJB0wPi3jZwPU8vHQWq2jLc=",
            ),
            (
                "application/json",
                r#"{"event_type":"{{event_type}}","summary_title":{{summary_title}}}"#,
                r#"{"event_type":"test","summary_title":"Test Notification"}"#,
                "v1,rHVbd/NDD79he8r8iApgPknWRUv3VdPnEPfucrvrcZw=",
            ),
        ] {
            let settings = settings(&[
                (Setting::SigningSecret, "synthetic-signing-key"),
                (Setting::ContentType, content_type),
                (Setting::BodyTemplate, template),
            ]);
            let (request, sent) = request(&settings, Ok(TIMESTAMP)).expect("a request");
            assert_eq!(sent, body);
            assert_eq!(request.headers.len(), 5);
            assert_eq!(request.headers["webhook-id"], "evt-1");
            assert_eq!(request.headers["webhook-timestamp"], "1777464000");
            assert_eq!(request.headers["webhook-signature"], signature);
        }
    }

    #[test]
    fn a_second_attempt_keeps_the_id_and_is_signed_for_its_own_time() {
        let settings = settings(&[(Setting::SigningSecret, "synthetic-signing-key")]);
        let (first, _) = request(&settings, Ok(TIMESTAMP)).expect("a request");
        let (second, _) = request(&settings, Ok(TIMESTAMP + 60)).expect("a request");
        assert_eq!(first.headers["webhook-id"], second.headers["webhook-id"]);
        assert_ne!(
            first.headers["webhook-signature"],
            second.headers["webhook-signature"]
        );
    }

    #[test]
    fn without_a_secret_nothing_is_signed_and_the_clock_is_not_needed() {
        let (request, _) = request(&settings(&[]), Err(ClockBeforeEpoch)).expect("a request");
        let names: Vec<_> = request.headers.keys().map(String::as_str).collect();
        assert_eq!(names, ["Content-Type", "User-Agent"]);
    }

    #[test]
    fn a_request_that_cannot_be_dated_is_a_typed_error_without_the_secret() {
        let settings = settings(&[(Setting::SigningSecret, "synthetic-signing-key")]);
        let Err(error) = request(&settings, Err(ClockBeforeEpoch)) else {
            panic!("a signature needs a time");
        };
        assert_eq!(error.code, PluginErrorCode::Temporary);
        assert!(!format!("{error:?}").contains("synthetic-signing-key"));
    }
}
