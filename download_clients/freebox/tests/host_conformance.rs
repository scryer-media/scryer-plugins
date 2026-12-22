//! Conformance against the real Scryer download-client host, run on the
//! RELEASE artifact.
//!
//! The suite itself lives in `scryer-plugin-conformance`, which builds the
//! shipping `wasm32-wasip2` component and drives it the way the host does.
//! What stays here is what is genuinely this plugin's: its descriptor identity
//! and its artifact name.

use scryer_plugin_conformance::download_client::DownloadClientConformance;

#[test]
fn freebox_release_wasm_conforms_to_the_download_client_host_contract() {
    DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "freebox")
        .wasm("freebox_download_client.wasm")
        .run();
}

/// Reports the memory one add takes; it checks only that the add succeeds.
#[test]
#[ignore = "reports a measurement"]
fn measure_add_memory() {
    use scryer_plugin_conformance::HttpReply;
    use scryer_plugin_conformance::download_client::{AddMeasurement, AddPayload};

    let measurement = AddMeasurement::new(
        AddPayload::Torrent,
        &[
            ("host", "freebox.test.invalid"),
            ("app_id", "synthetic.app"),
            ("app_token", "synthetic-token"),
            ("destination_directory", "/downloads"),
        ],
    );
    DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "freebox")
        .wasm("freebox_download_client.wasm")
        .measure_add(&measurement, || {
            |_: &_| {
                HttpReply::ok(
                    &serde_json::json!({"success": true, "result": {
                        "challenge": "synthetic", "session_token": "synthetic",
                        "permissions": {"downloader": true}, "id": 1
                    }})
                    .to_string(),
                )
            }
        });
}
