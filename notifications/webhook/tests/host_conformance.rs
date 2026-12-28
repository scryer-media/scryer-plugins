//! Conformance against the real Scryer notification host, run on the RELEASE
//! artifact.
//!
//! The suite itself lives in `scryer-plugin-conformance`, which builds the
//! shipping `wasm32-wasip2` component and drives it the way the host does.
//! What stays here is what is genuinely this channel's: its descriptor
//! identity, the configuration Scryer would have resolved for it, and the
//! endpoint a delivery has to reach.

use std::collections::BTreeMap;

use scryer_plugin_conformance::notification::{
    NotificationConformance, call_notification, instantiate, test_request,
};
use scryer_plugin_conformance::{HttpScript, Script};
use scryer_plugin_sdk::command::{PluginNotificationCommand, PluginNotificationCommandResult};
use scryer_plugin_sdk::{NotificationEventType, PluginErrorCode, PluginResult};

// An unset `webhook_url` is a typed `InvalidConfig` error naming the setting,
// so the family's missing-required-setting check runs.
//
// A non-success answer from the endpoint is a typed plugin error carrying its
// code (`UpstreamUnavailable` for a 5xx) rather than an unsuccessful delivery;
// the shared suite accepts that typed answer, and the check below pins this
// channel's codes.

const URL: &str = "https://webhook.test.invalid/hook";

fn conformance_with(settings: &[(&str, &str)]) -> NotificationConformance {
    settings.iter().fold(
        NotificationConformance::new(env!("CARGO_MANIFEST_DIR"), "webhook")
            .wasm("webhook_notification.wasm")
            .config("webhook_url", URL)
            .expects_url_prefix(URL)
            .required_setting("webhook_url"),
        |conformance, (key, value)| conformance.config(key, value),
    )
}

#[test]
fn webhook_release_wasm_conforms_to_the_notification_host_contract() {
    let conformance = conformance_with(&[]);
    let outcome = conformance.run();

    // The URL alone, as a configuration saved before the other settings
    // existed holds it: one POST of the structured event.
    let [request] = outcome.send.requests.as_slice() else {
        panic!("one delivery is one request: {:?}", outcome.send.requests);
    };
    assert_eq!(request.method.as_deref(), Some("POST"));
    assert_eq!(
        request.headers,
        BTreeMap::from([
            ("Content-Type".to_string(), "application/json".to_string()),
            (
                "User-Agent".to_string(),
                "scryer-webhook-plugin/0.1".to_string()
            ),
        ])
    );
    assert_eq!(
        std::str::from_utf8(&request.body).expect("the body is text"),
        r#"{"schema_version":1,"event_type":"test","event_id":"evt-1","occurred_at":"2026-04-29T12:00:00Z","is_test":true,"summary_title":"Test Notification","summary_message":"This is a test.","app":{"name":"Scryer","version":"test"},"title":{"name":"Example Show","facet":"tv","year":2026,"path":"/media/TV/Example Show"},"file":{"primary_path":"/media/TV/Example Show/S01E01.mkv"},"media_files":[{"path":"/media/TV/Example Show/S01E01.mkv"}]}"#
    );

    let wasm = conformance.wasm_path();

    let configured = conformance_with(&[
        ("method", "PATCH"),
        ("content_type", "application/x-www-form-urlencoded"),
        ("auth_type", "bearer"),
        ("auth_token", "synthetic-token"),
        ("custom_headers", "X-Source: scryer"),
        (
            "body_template",
            "headline={{summary_title}}\nyear={{title_year}}",
        ),
        ("accepted_statuses", "409"),
    ]);
    let (mut store, plugin) = instantiate(
        &wasm,
        Script {
            http: HttpScript::status(409, Vec::new()),
            ..configured.script()
        },
    );
    let result = call_notification(
        &mut store,
        &plugin,
        PluginNotificationCommand::Send(test_request(NotificationEventType::Test)),
    );
    let PluginNotificationCommandResult::Send(PluginResult::Ok(response)) = result else {
        panic!("a listed status is a delivery: {result:?}");
    };
    assert!(response.success);
    let [request] = store.data().script.requests.as_slice() else {
        panic!("one delivery is one request");
    };
    assert_eq!(request.method.as_deref(), Some("PATCH"));
    assert_eq!(request.url, URL);
    assert_eq!(
        request.header("Authorization"),
        Some("Bearer synthetic-token")
    );
    assert_eq!(request.header("X-Source"), Some("scryer"));
    assert_eq!(
        request.header("Content-Type"),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(request.body, b"headline=Test+Notification&year=2026");

    // A setting that cannot be used sends nothing.
    let unusable = conformance_with(&[("body_template", r#"{"a":"{{titel}}"}"#)]);
    let (mut store, plugin) = instantiate(&wasm, unusable.script());
    let result = call_notification(
        &mut store,
        &plugin,
        PluginNotificationCommand::Send(test_request(NotificationEventType::Test)),
    );
    let PluginNotificationCommandResult::Send(PluginResult::Err(error)) = result else {
        panic!("an unknown placeholder must be refused: {result:?}");
    };
    assert_eq!(error.code, PluginErrorCode::InvalidConfig);
    assert_eq!(
        error.public_message,
        "the body_template setting names an unknown placeholder on line 1: titel"
    );
    assert!(store.data().script.requests.is_empty());

    for (status, code) in [
        (500, PluginErrorCode::UpstreamUnavailable),
        (401, PluginErrorCode::AuthFailed),
    ] {
        let script = Script {
            http: HttpScript::status(status, b"synthetic upstream answer".to_vec()),
            ..conformance.script()
        };
        let (mut store, plugin) = instantiate(&wasm, script);
        let result = call_notification(
            &mut store,
            &plugin,
            PluginNotificationCommand::Send(test_request(NotificationEventType::Test)),
        );
        let PluginNotificationCommandResult::Send(PluginResult::Err(error)) = result else {
            panic!("HTTP {status} must be a typed plugin error: {result:?}");
        };
        assert_eq!(error.code, code, "HTTP {status}");
        assert!(!format!("{error:?}").contains("synthetic upstream answer"));
    }
}
