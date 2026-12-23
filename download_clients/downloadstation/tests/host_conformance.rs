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
fn downloadstation_release_wasm_conforms_to_the_download_client_host_contract() {
    DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "downloadstation")
        .wasm("downloadstation_download_client.wasm")
        .run();
}

fn add_measurement() -> AddMeasurement {
    AddMeasurement::new(
        AddPayload::Torrent,
        &[
            ("host", "nas.test.invalid"),
            ("username", "user"),
            ("password", "synthetic-password"),
            ("directory", "downloads"),
        ],
    )
}

fn add_answers() -> impl FnMut(&PluginHttpRequest) -> HttpReply + Send + 'static {
    {
        let mut added = false;
        move |request: &PluginHttpRequest| {
            let data = if request.url.contains("SYNO.API.Info") {
                serde_json::json!({
                    "SYNO.API.Auth": {"path": "auth.cgi", "minVersion": 1, "maxVersion": 7},
                    "SYNO.DownloadStation2.Task": {
                        "path": "entry.cgi", "minVersion": 1, "maxVersion": 2
                    },
                    "SYNO.DSM.Info": {
                        "path": "entry.cgi", "minVersion": 2, "maxVersion": 2
                    },
                })
            } else if request.url.contains("SYNO.API.Auth") {
                serde_json::json!({"sid": "synthetic"})
            } else if request.url.contains("SYNO.DSM.Info") {
                serde_json::json!({"serial": "SYNTHETIC1"})
            } else if request.url.contains("method=list") {
                if added {
                    serde_json::json!({"total": 1, "task": [{
                        "id": "dbid_1", "title": "Synthetic.Series.S01E01",
                        "type": "bt", "status": 2,
                        "additional": {
                            "detail": {"uri": "Synthetic.Series.S01E01"}
                        }
                    }]})
                } else {
                    serde_json::json!({"total": 0, "task": []})
                }
            } else {
                added = true;
                serde_json::json!({})
            };
            let answer = serde_json::json!({"success": true, "data": data});
            HttpReply::ok(&answer.to_string())
        }
    }
}

#[test]
fn an_add_leaves_the_file_on_the_host() {
    DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "downloadstation")
        .wasm("downloadstation_download_client.wasm")
        .assert_an_add_leaves_the_file_on_the_host(&add_measurement(), add_answers());
}

/// Reports the memory one add takes; it checks only that the add succeeds.
#[test]
#[ignore = "reports a measurement"]
fn measure_add_memory() {
    DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "downloadstation")
        .wasm("downloadstation_download_client.wasm")
        .measure_add(&add_measurement(), add_answers);
}
