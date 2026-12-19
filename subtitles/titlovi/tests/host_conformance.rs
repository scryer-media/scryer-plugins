//! Conformance against the real Scryer subtitle host, run on the RELEASE
//! artifact.
//!
//! The suite itself lives in `scryer-plugin-conformance`, which builds the
//! shipping `wasm32-wasip2` component and drives it the way the host does.
//! What stays here is this provider's own part: its identity, its login
//! probe, and its download link.

use scryer_plugin_conformance::subtitle::SubtitleConformance;
use scryer_plugin_sdk::PluginErrorCode;

const API_BASE: &str = "https://kodi.titlovi.com/api/subtitles";
const ZIP_BYTES: &[u8] = b"PK\x03\x04 pretend this is a subtitle archive";

#[test]
fn titlovi_release_wasm_conforms_to_the_subtitle_host_contract() {
    SubtitleConformance::new(env!("CARGO_MANIFEST_DIR"), "titlovi")
        .wasm("titlovi_subtitle_provider.wasm")
        .config("username", "test-user")
        .config("password", "test-pass")
        .validate_route(
            "/gettoken",
            200,
            br#"{"Token":"test-token","UserId":4242,"ExpirationDate":"2099-01-01T00:00:00"}"#
                .to_vec(),
        )
        .validate_reads_config("username")
        .validate_url(&format!(
            "{API_BASE}/gettoken?username=test-user&password=test-pass&json=True"
        ))
        .download_route("titlovi.com/download/", 200, ZIP_BYTES.to_vec())
        .download_reference("1-900001")
        .download_expects_bytes(ZIP_BYTES.to_vec())
        .download_expects_format("zip")
        .download_expects_filename("titlovi-900001.zip")
        .download_expects_call("http:https://titlovi.com/download/?type=1&mediaid=900001")
        .refused_expects_code(PluginErrorCode::UpstreamUnavailable)
        .run();
}
