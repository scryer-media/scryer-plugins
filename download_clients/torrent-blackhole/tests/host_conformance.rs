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
fn torrent_blackhole_release_wasm_conforms_to_the_download_client_host_contract() {
    DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "torrent-blackhole")
        .wasm("torrent_blackhole_download_client.wasm")
        .run();
}

fn add_measurement(folder: &str) -> AddMeasurement {
    AddMeasurement::new(
        AddPayload::Torrent,
        &[("torrent_folder", "/folder"), ("watch_folder", "/folder")],
    )
    .folder(
        &std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(env!("CARGO_PKG_NAME"))
            .join(folder),
    )
}

fn add_answers() -> impl FnMut(&PluginHttpRequest) -> HttpReply + Send + 'static {
    |_: &PluginHttpRequest| HttpReply::ok("")
}

#[test]
fn an_add_leaves_the_file_on_the_host() {
    DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "torrent-blackhole")
        .wasm("torrent_blackhole_download_client.wasm")
        .assert_an_add_leaves_the_file_on_the_host(&add_measurement("held-add"), add_answers());
}

/// Reports the memory one add takes; it checks only that the add succeeds.
#[test]
#[ignore = "reports a measurement"]
fn measure_add_memory() {
    DownloadClientConformance::new(env!("CARGO_MANIFEST_DIR"), "torrent-blackhole")
        .wasm("torrent_blackhole_download_client.wasm")
        .measure_add(&add_measurement("measure-add"), add_answers);
}
