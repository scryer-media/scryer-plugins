//! Conformance against the real Scryer subtitle host, run on the RELEASE
//! artifact.
//!
//! The suite itself lives in `scryer-plugin-conformance`, which builds the
//! shipping `wasm32-wasip2` component and drives it the way the host does.
//! What stays here is this provider's own part: its identity, the shape of its
//! validation probe, and its download.

use scryer_plugin_conformance::subtitle::SubtitleConformance;
use scryer_plugin_sdk::PluginErrorCode;

/// Subvault's API base is a compiled-in constant, so the URL assertions pin
/// the advertised base.
const API_BASE: &str = "https://api.subvault.tv";
const SUBTITLE_ID: &str = "SynthSub0123";
const SRT_BYTES: &[u8] = b"1\n00:00:01,000 --> 00:00:02,000\nSynthetic line\n";

#[test]
fn subvault_release_wasm_conforms_to_the_subtitle_host_contract() {
    SubtitleConformance::new(env!("CARGO_MANIFEST_DIR"), "subvault")
        .wasm("subvault_subtitle_provider.wasm")
        .validate_route(
            "/shows/external/tvdb/",
            200,
            br#"{"shows":[{"id":"ShowA1","name":"Synthetic Harbor","nbSeasons":1,"seasons":[1],"tvDbId":73739,"tmdbId":1,"slug":"synthetic-harbor"}]}"#.to_vec(),
        )
        // A public API: the probe is the documented TVDB lookup, nothing more.
        .validate_url(&format!("{API_BASE}/shows/external/tvdb/73739"))
        .download_route("/subtitles/download/", 200, SRT_BYTES.to_vec())
        .download_reference(SUBTITLE_ID)
        .download_expects_bytes(SRT_BYTES.to_vec())
        .download_expects_format("srt")
        .download_expects_filename(&format!("{SUBTITLE_ID}.srt"))
        .download_expects_call(&format!("http:{API_BASE}/subtitles/download/{SUBTITLE_ID}"))
        // A refused egress is an unreachable upstream, typed.
        .refused_expects_code(PluginErrorCode::UpstreamUnavailable)
        .run();
}
