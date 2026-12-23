//! What this plugin sends to ameNZB and what it makes of the answers: the
//! feed search, the release page and the subtitle file.

use newznab_common::test_host::{
    self, Answer, CAPABILITIES, requested_urls, run, set_capabilities,
};
use serde_json::{Value, json};

use super::*;

/// The scripted host with held payloads: a download takes the next answer of
/// the running script, and its body stays here as it does on the host.
mod held_host {
    use std::cell::RefCell;
    use std::future::Future;
    use std::pin::Pin;

    use scryer_plugin_pdk::held::{
        HeldError, HeldHost, HeldHttpError, HeldHttpHost, HostHttpRequest, HostHttpResponse,
        install_held_host, install_held_http_host,
    };
    use scryer_plugin_pdk::runtime::{self, PluginHttpRequest};

    thread_local! {
        static HELD: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
    }

    struct Host;

    fn with<T>(payload: u32, read: impl FnOnce(&mut Vec<u8>) -> T) -> Result<T, HeldError> {
        HELD.with_borrow_mut(|held| {
            held.get_mut(payload as usize)
                .map(read)
                .ok_or(HeldError::UnknownPayload)
        })
    }

    fn hold(bytes: Vec<u8>) -> u32 {
        HELD.with_borrow_mut(|held| {
            held.push(bytes);
            u32::try_from(held.len() - 1).expect("a payload number")
        })
    }

    impl HeldHost for Host {
        fn length(&self, payload: u32) -> Result<u64, HeldError> {
            with(payload, |bytes| bytes.len() as u64)
        }

        fn read(&self, payload: u32, offset: u64, length: u32) -> Result<Vec<u8>, HeldError> {
            with(payload, |bytes| {
                let rest = bytes.get(offset as usize..).unwrap_or_default();
                rest[..rest.len().min(length as usize)].to_vec()
            })
        }

        fn create(&self) -> Result<u32, HeldError> {
            Ok(hold(Vec::new()))
        }

        fn append(&self, payload: u32, bytes: &[u8]) -> Result<(), HeldError> {
            with(payload, |held| held.extend_from_slice(bytes))
        }

        fn release(&self, payload: u32) {
            let _ = with(payload, Vec::clear);
        }
    }

    impl HeldHttpHost for Host {
        fn http(
            &self,
            request: HostHttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<HostHttpResponse, HeldHttpError>> + '_>> {
            assert!(request.body.is_empty(), "a download sends no body");
            Box::pin(async move {
                let response = runtime::http_fields(PluginHttpRequest {
                    url: request.url,
                    method: Some(request.method),
                    headers: request.headers.into_iter().collect(),
                    body: Vec::new(),
                })
                .await
                .map_err(|_| HeldHttpError::Transport)?;
                let length = response.body.len() as u64;
                Ok(HostHttpResponse {
                    status: response.status,
                    headers: response.headers,
                    body: hold(response.body),
                    length,
                })
            })
        }
    }

    pub fn install() {
        install_held_host(&Host);
        install_held_http_host(&Host);
    }

    /// What the host still holds under the number a reply names.
    pub fn content(number: u32) -> Vec<u8> {
        with(number, |bytes| bytes.clone()).expect("the host holds the payload")
    }
}

const RELEASE_PAGE: &str = r#"<html><table id="subtitlesBody">
<tr><td>eng</td><td>Dialogue <span>Default</span></td><td>ass</td><td>31 KB</td><td><a href="/release/123/subtitles/10">get</a></td></tr>
<tr><td>fre</td><td>Signs</td><td>srt</td><td>3 KB</td><td><a href="/release/123/subtitles/11">get</a></td></tr>
</table></html>"#;

fn config() -> AmenzbConfig {
    AmenzbConfig {
        base_url: "https://nab.example.invalid".to_string(),
        api_key: "synthetic-key-0123".to_string(),
        api_path: DEFAULT_API_PATH.to_string(),
        max_results: 20,
        max_detail_fetches: DEFAULT_MAX_DETAIL_FETCHES,
        category: Some(DEFAULT_CATEGORY.to_string()),
        healthy_only: false,
    }
}

fn request(external_ids: Value) -> SubtitlePluginSearchRequest {
    serde_json::from_value(json!({
        "media_kind": "episode",
        "facet": "anime",
        "title": "Synthetic Show",
        "season": 1,
        "episode": 2,
        "external_ids": external_ids,
        "languages": ["eng"],
    }))
    .expect("subtitle search request")
}

fn feed(items: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/"><channel><title>Synthetic</title>{items}</channel></rss>"#
    )
}

fn release() -> String {
    feed(
        r#"<item><title>Synthetic.Show.S01E02</title><guid>https://nab.example.invalid/release/123</guid><link>https://nab.example.invalid/get/123.nzb</link><enclosure url="https://nab.example.invalid/get/123.nzb" length="1000" type="application/x-nzb"/><newznab:attr name="grabs" value="7"/></item>"#,
    )
}

fn search_with(
    external_ids: Value,
    answers: impl IntoIterator<Item = Answer>,
) -> Result<Vec<SubtitlePluginCandidate>, PluginError> {
    test_host::script(&[], answers);
    set_capabilities(Answer::ok(CAPABILITIES));
    run(subtitle_search_impl(&config(), &request(external_ids))).map_err(plugin_error)
}

#[test]
fn a_release_found_by_series_id_offers_its_subtitles_in_the_asked_language() {
    let candidates = search_with(
        json!({"tvdb_id": ["12345"]}),
        [Answer::ok(release()), Answer::ok(RELEASE_PAGE)],
    )
    .expect("search");
    assert_eq!(
        requested_urls(),
        [
            "https://nab.example.invalid/api?t=caps&apikey=synthetic-key-0123",
            "https://nab.example.invalid/api?apikey=synthetic-key-0123&cat=5070&ep=2&extended=1&limit=20&offset=0&season=1&sub_lang=en&t=tvsearch&tvdbid=12345",
            "https://nab.example.invalid/release/123",
        ]
    );

    assert_eq!(candidates.len(), 1);
    let candidate = &candidates[0];
    assert_eq!(candidate.language, "eng");
    assert_eq!(candidate.download_count, Some(7));
    assert_eq!(
        candidate.release_info.as_deref(),
        Some("Synthetic.Show.S01E02 / Dialogue Default (default) / 31 KB")
    );
    let reference: Value = serde_json::from_str(&candidate.provider_file_id).expect("reference");
    assert_eq!(
        reference["url"],
        "https://nab.example.invalid/release/123/subtitles/10"
    );
    assert_eq!(reference["filename"], "amenzb-123-10.ass");
}

#[test]
fn a_series_id_without_releases_falls_back_to_the_title() {
    let candidates =
        search_with(json!({"tvdb_id": ["12345"]}), [Answer::ok(feed(""))]).expect("search");
    assert!(candidates.is_empty());
    let sent = requested_urls();
    let last = sent.last().expect("a request");
    assert!(last.contains("&q=Synthetic+Show&"), "{last}");
    assert!(!last.contains("tvdbid"), "{last}");
}

#[test]
fn feed_errors_reach_the_host_classified() {
    let cases = [
        (
            r#"<error code="100" description="Incorrect user credentials"/>"#,
            codes::INVALID_API_KEY,
        ),
        (
            "<html><body>Maintenance</body></html>",
            codes::INVALID_RESPONSE,
        ),
    ];
    for (body, expected) in cases {
        let error = search_with(json!({}), [Answer::ok(body)]).expect_err("an error");
        assert_eq!(error.code, PluginErrorCode::from(expected), "{body}");
    }
}

/// With the local hit budget spent, a search asks nothing of ameNZB and tells
/// the host to wait until the hour is over.
#[test]
fn a_spent_hit_budget_defers_the_search_to_the_next_hour() {
    for external_ids in [json!({}), json!({"tvdb_id": ["12345"]})] {
        test_host::script(&[], [Answer::ok(release())]);
        set_capabilities(Answer::ok(CAPABILITIES));
        let spent = newznab_common::reserve_hit_budget_uses(&config().http_behavior(), 450)
            .expect("the budget has room")
            .expect("a budget");
        assert_eq!((spent.hourly_count, spent.hourly_limit), (450, 450));

        let outcome = run(subtitle_search_impl(&config(), &request(external_ids)));
        let error = match search_outcome(outcome) {
            PluginResult::Err(error) => error,
            PluginResult::Ok(response) => panic!("no deferral: {response:?}"),
        };
        assert_eq!(error.code, PluginErrorCode::RateLimited);
        // The scripted clock reads 800 seconds past the hour.
        assert_eq!(error.retry_after_seconds, Some(2_800));
        assert!(error.details.is_some());
        assert!(requested_urls().is_empty());
    }
}

#[test]
fn a_download_returns_the_file_under_the_name_the_server_gives() {
    held_host::install();
    let reference: AmenzbDownloadRef = serde_json::from_value(json!({
        "url": "https://nab.example.invalid/release/123/subtitles/10",
        "release_id": "123",
        "subtitle_id": "10",
        "filename": "amenzb-123-10.srt",
        "language": "eng",
        "format": "srt",
        "label": "Dialogue",
    }))
    .expect("reference");
    let body = "1\n00:00:01,000 --> 00:00:02,000\nHello\n";
    test_host::script(
        &[],
        [Answer::ok(body)
            .header("Content-Type", "text/plain")
            .header("Content-Disposition", "attachment; filename=\"named.srt\"")],
    );
    let download = run(subtitle_download_impl(&config(), &reference))
        .map_err(plugin_error)
        .expect("download");
    assert_eq!(
        requested_urls(),
        ["https://nab.example.invalid/release/123/subtitles/10"]
    );
    assert!(download.content_base64.is_empty());
    let held = download
        .held_content
        .expect("the reply names the held file");
    assert_eq!(held_host::content(held), body.as_bytes());
    assert_eq!(download.format, "srt");
    assert_eq!(download.filename.as_deref(), Some("named.srt"));
    assert_eq!(download.content_type.as_deref(), Some("text/plain"));
}

#[test]
fn the_configuration_fields_keep_their_keys_and_order() {
    let keys: Vec<String> = config_fields().into_iter().map(|field| field.key).collect();
    assert_eq!(
        keys,
        [
            "base_url",
            "api_key",
            "api_path",
            "max_results",
            "max_detail_fetches",
            "category",
            "healthy_only",
            "hourly_hit_cap",
            "daily_hit_cap",
        ]
    );
}
