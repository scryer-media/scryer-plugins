//! Conformance against the real Scryer download-client host, run on the
//! RELEASE artifact.
//!
//! The suite itself lives in `scryer-plugin-conformance`, which builds the
//! shipping `wasm32-wasip2` component and drives it the way the host does.
//! What stays here is what is genuinely this plugin's: its descriptor identity
//! and its artifact name.

use scryer_plugin_conformance::HttpReply;
use scryer_plugin_conformance::download_client::{
    AddMeasurement, AddPayload, DownloadClientConformance,
};
use scryer_plugin_sdk::host::PluginHttpRequest;

#[test]
fn deluge_release_wasm_conforms_to_the_download_client_host_contract() {
    DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "deluge")
        .wasm("deluge_download_client.wasm")
        .run();
}

/// Deluge answers a wrong Web UI password with `{"result": false}` on
/// `auth.login`; the operator must see that the password was refused, not a
/// generic failure the host retries.
#[test]
fn a_refused_password_reports_its_code_through_the_component() {
    use scryer_plugin_conformance::download_client::{call_download_client, instantiate};
    use scryer_plugin_conformance::{
        ConfigSource, HttpReply, HttpRoute, HttpScript, Script, StateSource,
    };
    use scryer_plugin_sdk::command::{
        PluginDownloadClientCommand as Command, PluginDownloadClientCommandResult as Result,
    };
    use scryer_plugin_sdk::{PluginErrorCode, PluginResult};

    let suite = DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "deluge")
        .wasm("deluge_download_client.wasm");
    let script = Script {
        config: ConfigSource::Resolved(
            [
                ("host".into(), "deluge.test.invalid".into()),
                ("password".into(), "synthetic-password".into()),
            ]
            .into(),
        ),
        state: StateSource::Stored(Default::default()),
        http: HttpScript::Routed(vec![HttpRoute::any(HttpReply::ok(
            r#"{"result": false, "error": null, "id": 1}"#,
        ))]),
        ..Default::default()
    };
    let (mut store, plugin) = instantiate(&suite.wasm_path(), script);
    let result = call_download_client(&mut store, &plugin, Command::TestConnection);
    let Result::TestConnection(PluginResult::Err(error)) = result else {
        panic!("a refused password must be a typed plugin error: {result:?}");
    };
    assert_eq!(
        error.code,
        PluginErrorCode::from("invalid_username_password"),
        "{error:?}"
    );
    assert!(!error.public_message.contains("synthetic-password"));
}

/// A recent listing limited to some categories answers with the completed
/// torrents of those categories, never with the whole session.
#[test]
fn a_scoped_recent_listing_is_the_scoped_completed_listing() {
    use scryer_plugin_conformance::download_client::{call_download_client, instantiate_with};
    use scryer_plugin_conformance::{
        ConfigSource, HostErrorKind, HostResponder, HttpReply, HttpRoute, HttpScript, Script,
        StateSource, default_respond,
    };
    use scryer_plugin_sdk::command::{
        PluginDownloadClientCommand as Command, PluginDownloadClientCommandResult as Result,
    };
    use scryer_plugin_sdk::host::{PluginHostRequest, PluginHostResponse};
    use scryer_plugin_sdk::{
        PluginDownloadFeedbackScope, PluginDownloadScopedListRequest,
        PluginDownloadScopedRecentCompletedRequest, PluginResult,
    };

    const SERIES: &str = "1111111111111111111111111111111111111111";
    const MOVIE: &str = "2222222222222222222222222222222222222222";

    struct RpcHost;
    impl HostResponder for RpcHost {
        fn respond(
            &mut self,
            request: PluginHostRequest,
            script: &mut Script,
        ) -> std::result::Result<PluginHostResponse, HostErrorKind> {
            if let PluginHostRequest::Http(http) = &request {
                let rpc: serde_json::Value = serde_json::from_slice(&http.body).unwrap_or_default();
                let done = |hash: &str, name: &str, label: &str| {
                    serde_json::json!({
                        "hash": hash, "name": name, "state": "Seeding", "is_finished": true,
                        "progress": 100.0, "save_path": "/downloads", "total_size": 100,
                        "label": label
                    })
                };
                let result = match rpc["method"].as_str() {
                    Some("web.update_ui") => serde_json::json!({"torrents": {
                        SERIES: done(SERIES, "Synthetic.Series.S01E01", "series"),
                        MOVIE: done(MOVIE, "Synthetic.Movie.2020", "movie"),
                    }}),
                    _ => serde_json::json!(true),
                };
                let reply = HttpReply::ok(
                    &serde_json::json!({"result": result, "error": null, "id": rpc["id"]})
                        .to_string(),
                )
                .with_header("Set-Cookie", "_session_id=synthetic; Path=/");
                script.http = HttpScript::Routed(vec![HttpRoute::any(reply)]);
            }
            default_respond(request, script)
        }
    }

    let suite = DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "deluge")
        .wasm("deluge_download_client.wasm");
    let script = Script {
        config: ConfigSource::Resolved(
            [
                ("host".into(), "deluge.test.invalid".into()),
                ("password".into(), "synthetic-password".into()),
            ]
            .into(),
        ),
        state: StateSource::Stored(Default::default()),
        ..Default::default()
    };
    let (mut store, plugin) = instantiate_with(&suite.wasm_path(), script, RpcHost);
    let scope = PluginDownloadFeedbackScope {
        categories: vec!["series".to_string()],
    };
    let mut hashes = |command: Command| -> Vec<String> {
        let mut hashes: Vec<String> = match call_download_client(&mut store, &plugin, command) {
            Result::ListCompleted(PluginResult::Ok(items)) => items,
            Result::ListCompletedScoped(PluginResult::Ok(response))
            | Result::ListRecentCompletedScoped(PluginResult::Ok(response)) => response.items,
            other => panic!("listing failed: {other:?}"),
        }
        .into_iter()
        .map(|item| item.client_item_id)
        .collect();
        hashes.sort();
        hashes
    };
    assert_eq!(hashes(Command::ListCompleted), [SERIES, MOVIE]);
    assert_eq!(
        hashes(Command::ListCompletedScoped(
            PluginDownloadScopedListRequest {
                scope: scope.clone()
            }
        )),
        [SERIES]
    );
    assert_eq!(
        hashes(Command::ListRecentCompletedScoped(
            PluginDownloadScopedRecentCompletedRequest { limit: 50, scope }
        )),
        [SERIES]
    );
}

fn add_measurement() -> AddMeasurement {
    AddMeasurement::new(
        AddPayload::Torrent,
        &[
            ("host", "deluge.test.invalid"),
            ("password", "synthetic-password"),
        ],
    )
}

fn add_answers() -> impl FnMut(&PluginHttpRequest) -> HttpReply + Send + 'static {
    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    {
        |request: &PluginHttpRequest| {
            let rpc: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
            let result = match rpc["method"].as_str() {
                Some("core.add_torrent_file") => serde_json::json!(HASH),
                Some("system.listMethods" | "label.get_labels" | "core.get_enabled_plugins") => {
                    serde_json::json!(["Label"])
                }
                _ => serde_json::json!(true),
            };
            HttpReply::ok(
                &serde_json::json!({"result": result, "error": null, "id": rpc["id"]}).to_string(),
            )
            .with_header("Set-Cookie", "_session_id=synthetic; Path=/")
        }
    }
}

#[test]
fn an_add_leaves_the_file_on_the_host() {
    DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "deluge")
        .wasm("deluge_download_client.wasm")
        .assert_an_add_leaves_the_file_on_the_host(&add_measurement(), add_answers());
}

/// Reports the memory one add takes; it checks only that the add succeeds.
#[test]
#[ignore = "reports a measurement"]
fn measure_add_memory() {
    DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "deluge")
        .wasm("deluge_download_client.wasm")
        .measure_add(&add_measurement(), add_answers);
}
