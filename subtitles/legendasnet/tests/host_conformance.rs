//! Conformance against the real Scryer subtitle host, run on the RELEASE
//! artifact.
//!
//! The suite itself lives in `scryer-plugin-conformance`, which builds the
//! shipping `wasm32-wasip2` component and drives it the way the host does.
//! What stays here is this provider's own part: its identity, its login
//! probe, and a download that logs in before fetching the file.

use scryer_plugin_conformance::subtitle::SubtitleConformance;
use scryer_plugin_sdk::PluginErrorCode;

const API_BASE: &str = "https://legendas.net/api/v1";
const FILE_PATH: &str = "/uploads/test/Synthetic.Harbor.zip";
const ZIP_BYTES: &[u8] = b"PK\x03\x04 pretend this is a subtitle archive";

#[test]
fn legendasnet_release_wasm_conforms_to_the_subtitle_host_contract() {
    SubtitleConformance::new(env!("CARGO_MANIFEST_DIR"), "legendasnet")
        .wasm("legendasnet_subtitle_provider.wasm")
        .config("email", "test@example.invalid")
        .config("password", "test-pass")
        .validate_route("/login", 200, br#"{"access_token":"test-token"}"#.to_vec())
        .validate_reads_config("email")
        // The credentials travel in the body, never in the URL.
        .validate_url(&format!("{API_BASE}/login"))
        .download_route("/login", 200, br#"{"access_token":"test-token"}"#.to_vec())
        .download_route("/uploads/", 200, ZIP_BYTES.to_vec())
        .download_reference(FILE_PATH)
        .download_expects_bytes(ZIP_BYTES.to_vec())
        .download_expects_format("zip")
        .download_expects_filename("Synthetic.Harbor.zip")
        .download_expects_call(&format!("http:https://legendas.net{FILE_PATH}"))
        .refused_expects_code(PluginErrorCode::UpstreamUnavailable)
        .run();
}
