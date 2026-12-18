//! Conformance against the real Scryer subtitle host, run on the RELEASE
//! artifact.
//!
//! The suite itself lives in `scryer-plugin-conformance`, which builds the
//! shipping `wasm32-wasip2` component and drives it the way the host does.
//! What stays here is this provider's own part: its identity, the shape of its
//! validation probe, and its download.

use scryer_plugin_conformance::subtitle::SubtitleConformance;
use scryer_plugin_sdk::PluginErrorCode;

/// SubSource's API base is a compiled-in constant, so the URL assertions pin
/// the advertised base.
const API_BASE: &str = "https://api.subsource.net/api/v1";
const TEST_API_KEY: &str = "test-api-key";
const SUBTITLE_ID: &str = "4242";
const ZIP_BYTES: &[u8] = b"PK\x03\x04 pretend this is a subtitle archive";

#[test]
fn subsource_release_wasm_conforms_to_the_subtitle_host_contract() {
    SubtitleConformance::new(env!("CARGO_MANIFEST_DIR"), "subsource")
        .wasm("subsource_subtitle_provider.wasm")
        .config("api_key", TEST_API_KEY)
        .validate_route(
            "/movies/search",
            200,
            br#"{"success":true,"data":[]}"#.to_vec(),
        )
        .validate_reads_config("api_key")
        // The key travels in the X-API-Key header, never in the URL.
        .validate_url(&format!(
            "{API_BASE}/movies/search?searchType=text&q=inception"
        ))
        .download_route("/download", 200, ZIP_BYTES.to_vec())
        .download_reference(SUBTITLE_ID)
        .download_expects_bytes(ZIP_BYTES.to_vec())
        .download_expects_format("zip")
        .download_expects_filename(&format!("subsource-{SUBTITLE_ID}.zip"))
        .download_expects_call(&format!("http:{API_BASE}/subtitles/{SUBTITLE_ID}/download"))
        // A refused egress is an unreachable upstream, typed.
        .refused_expects_code(PluginErrorCode::UpstreamUnavailable)
        .run();
}
