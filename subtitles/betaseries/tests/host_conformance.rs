//! Conformance against the real Scryer subtitle host, run on the RELEASE
//! artifact.
//!
//! The suite itself lives in `scryer-plugin-conformance`, which builds the
//! shipping `wasm32-wasip2` component and drives it the way the host does.
//! What stays here is this provider's own part: its identity, the shape of its
//! validation probe, and its download.

use scryer_plugin_conformance::subtitle::SubtitleConformance;
use scryer_plugin_sdk::PluginErrorCode;

const API_BASE: &str = "https://api.betaseries.com";
const TEST_API_KEY: &str = "test-api-key";
const SUBTITLE_ID: &str = "1001";
const ZIP_BYTES: &[u8] = b"PK\x03\x04 pretend this is a subtitle archive";

#[test]
fn betaseries_release_wasm_conforms_to_the_subtitle_host_contract() {
    SubtitleConformance::new(env!("CARGO_MANIFEST_DIR"), "betaseries")
        .wasm("betaseries_subtitle_provider.wasm")
        .config("api_key", TEST_API_KEY)
        .validate_route(
            "/shows/episodes",
            200,
            br#"{"episodes":[],"errors":[]}"#.to_vec(),
        )
        .validate_reads_config("api_key")
        // The key travels in the X-BetaSeries-Key header, never in the URL.
        .validate_url(&format!(
            "{API_BASE}/shows/episodes?thetvdb_id=73739&season=1&episode=1&subtitles=1&v=3.0"
        ))
        .download_route("/srt/", 200, ZIP_BYTES.to_vec())
        .download_reference(SUBTITLE_ID)
        .download_expects_bytes(ZIP_BYTES.to_vec())
        .download_expects_format("zip")
        .download_expects_filename(&format!("betaseries-{SUBTITLE_ID}.zip"))
        .download_expects_call(&format!(
            "http:https://www.betaseries.com/srt/{SUBTITLE_ID}"
        ))
        .refused_expects_code(PluginErrorCode::UpstreamUnavailable)
        .run();
}
