//! Conformance against the real Scryer subtitle host, run on the RELEASE
//! artifact.
//!
//! The suite itself lives in `scryer-plugin-conformance`, which builds the
//! shipping `wasm32-wasip2` component and drives it the way the host does.
//! What stays here is this provider's own part: its identity, its quota
//! probe, and its download endpoint.

use scryer_plugin_conformance::subtitle::SubtitleConformance;
use scryer_plugin_sdk::PluginErrorCode;

const API_BASE: &str = "https://api.subs.ro/v1.0";
const ZIP_BYTES: &[u8] = b"PK\x03\x04 pretend this is a subtitle archive";

#[test]
fn subsro_release_wasm_conforms_to_the_subtitle_host_contract() {
    SubtitleConformance::new(env!("CARGO_MANIFEST_DIR"), "subsro")
        .wasm("subsro_subtitle_provider.wasm")
        .config("api_key", "test-key")
        .validate_route(
            "/quota",
            200,
            br#"{"status":200,"meta":{"requestId":"test"},"quota":{"total":300,"used":1,"remaining":299,"type":"api_key"}}"#
                .to_vec(),
        )
        .validate_reads_config("api_key")
        // The key travels as a header, never in the URL.
        .validate_url(&format!("{API_BASE}/quota"))
        .download_route("/subtitle/800001/download", 200, ZIP_BYTES.to_vec())
        .download_reference("800001")
        .download_expects_bytes(ZIP_BYTES.to_vec())
        .download_expects_format("zip")
        .download_expects_filename("subsro-800001.zip")
        .download_expects_call(&format!("http:{API_BASE}/subtitle/800001/download"))
        .refused_expects_code(PluginErrorCode::UpstreamUnavailable)
        .run();
}
