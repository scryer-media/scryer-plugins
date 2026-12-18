//! Conformance against the real Scryer subtitle host, run on the RELEASE
//! artifact.
//!
//! The suite itself lives in `scryer-plugin-conformance`, which builds the
//! shipping `wasm32-wasip2` component and drives it the way the host does.
//! What stays here is this provider's own part: its identity, the shape of its
//! validation probe, and its two-hop download.

use scryer_plugin_conformance::subtitle::SubtitleConformance;
use scryer_plugin_sdk::PluginErrorCode;

const API_BASE: &str = "https://api.assrt.net/v1";
const TEST_TOKEN: &str = "test-token";
const SUBTITLE_ID: &str = "600001";
const FILE_URL: &str = "https://file0.assrt.net/download/600001/Synthetic.Harbor.zip?_=1";
const ZIP_BYTES: &[u8] = b"PK\x03\x04 pretend this is a subtitle archive";

#[test]
fn assrt_release_wasm_conforms_to_the_subtitle_host_contract() {
    let detail = format!(
        r#"{{"sub":{{"subs":[{{"id":600001,"filename":"Synthetic.Harbor.zip","url":"{FILE_URL}","filelist":[]}}]}},"status":0}}"#
    );
    SubtitleConformance::new(env!("CARGO_MANIFEST_DIR"), "assrt")
        .wasm("assrt_subtitle_provider.wasm")
        .config("api_token", TEST_TOKEN)
        .validate_route(
            "/user/quota",
            200,
            br#"{"user":{"quota":20},"status":0}"#.to_vec(),
        )
        .validate_reads_config("api_token")
        // The token travels as a bearer header, never in the URL.
        .validate_url(&format!("{API_BASE}/user/quota"))
        .download_route("/sub/detail", 200, detail.into_bytes())
        .download_route("file0.assrt.net", 200, ZIP_BYTES.to_vec())
        .download_reference(SUBTITLE_ID)
        .download_expects_bytes(ZIP_BYTES.to_vec())
        .download_expects_format("zip")
        .download_expects_filename("Synthetic.Harbor.zip")
        .download_expects_call(&format!("http:{API_BASE}/sub/detail?id={SUBTITLE_ID}"))
        .download_expects_call(&format!("http:{FILE_URL}"))
        .refused_expects_code(PluginErrorCode::UpstreamUnavailable)
        .run();
}
