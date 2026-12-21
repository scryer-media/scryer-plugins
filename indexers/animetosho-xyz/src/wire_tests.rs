//! What this plugin sends to AnimeTosho and what it makes of the answers.

use newznab_common::test_host::{
    self, Answer, CAPABILITIES, plugin_error, requested_urls, requests, run, set_capabilities,
};
use serde_json::{Value, json, to_value};

use super::*;

/// Search as the plugin's handler does, with settings read from a fixed table.
fn search_with(
    mode: DownloadMode,
    input: Value,
    answers: impl IntoIterator<Item = Answer>,
) -> Result<SearchResponse, scryer_plugin_pdk::PluginError> {
    test_host::script(&[], answers);
    set_capabilities(Answer::ok(CAPABILITIES));
    let config = animetosho_config_from(mode, |key| {
        Ok(match key {
            "base_url" => Some("https://feed.example.invalid".to_string()),
            "api_key" => Some("synthetic-key".to_string()),
            _ => None,
        })
    })
    .expect("config");
    let mut request: SearchRequest = serde_json::from_value(input).expect("search request");
    run(async {
        let mut response = if request.ids.contains_key("anidb_id") {
            execute_anidb_search(&config, &request, mode).await?
        } else {
            normalize_request(&mut request);
            execute_full_search(&config, &request, mode.extractor()).await?
        };
        annotate_response(&mut response, mode);
        Ok(response)
    })
    .map_err(|error: Error| plugin_error(&error))
}

fn entry(index: usize) -> String {
    format!(
        r#"{{"title":"[Group] Synthetic - {index:02}","link":"https://feed.example.invalid/view/{index}","timestamp":1766225472,"anidb_aid":4321,"anidb_eid":77,"nzb_url":"https://feed.example.invalid/{index}.nzb","torrent_url":"https://feed.example.invalid/{index}.torrent","info_hash":"0123456789ABCDEF0123456789ABCDEF01234567","magnet_uri":"magnet:?xt=urn:btih:AAAA","seeders":5,"leechers":6,"torrent_downloaded_count":9,"total_size":123456,"num_files":1}}"#
    )
}

fn page(entries: std::ops::Range<usize>) -> String {
    format!("[{}]", entries.map(entry).collect::<Vec<_>>().join(","))
}

#[test]
fn a_text_search_uses_the_feed_of_the_download_mode() {
    let cases = [
        (DownloadMode::Nzb, "newznab"),
        (DownloadMode::Torrent, "torznab"),
    ];
    for (mode, feed) in cases {
        search_with(
            mode,
            json!({"query": "Synthetic Show", "ids": {"tvdb_id": "12345"}, "season": 1, "episode": 2, "limit": 50}),
            [Answer::ok("<rss><channel></channel></rss>")],
        )
        .expect("search");
        assert_eq!(
            requested_urls(),
            [
                format!("https://feed.example.invalid/api/{feed}?t=caps&apikey=synthetic-key"),
                format!(
                    "https://feed.example.invalid/api/{feed}?apikey=synthetic-key&extended=1&limit=50&offset=0&q=Synthetic+Show&t=tvsearch"
                ),
            ]
        );
        for request in requests() {
            assert!(
                request
                    .headers
                    .iter()
                    .any(|(name, value)| name == "User-Agent" && value == DEFAULT_USER_AGENT)
            );
        }
    }
}

#[test]
fn an_anidb_search_reads_the_json_feed_and_describes_each_mode() {
    let input = json!({"query": "Synthetic Show", "ids": {"anidb_id": "4321"}, "facet": "anime", "absolute_episode": 14, "limit": 100});
    let common = json!({
        "title": "[Group] Synthetic - 01",
        "link": "https://feed.example.invalid/view/1",
        "info_url": "https://feed.example.invalid/view/1",
        "published_at": "2025-12-20T10:11:12Z",
        "size_bytes": 123456,
        "grabs": 9,
        "external_ids": {"anidb_id": "4321"},
    });
    let extra = |mode: &str| json!({"anidb_aid": 4321, "anidb_eid": 77, "num_files": 1, "download_mode": mode});
    let merged = |more: Value| {
        let mut value = common.clone();
        value
            .as_object_mut()
            .expect("object")
            .extend(more.as_object().expect("object").clone());
        value
    };

    let nzb =
        search_with(DownloadMode::Nzb, input.clone(), [Answer::ok(page(1..2))]).expect("search");
    assert_eq!(
        requested_urls(),
        ["https://feed.example.invalid/json?apikey=synthetic-key&aid=4321&q=14&page=1"]
    );
    assert_eq!(
        to_value(&nzb.results).expect("encode"),
        json!([merged(json!({
            "download_url": "https://feed.example.invalid/1.nzb",
            "protocol": "usenet",
            "source_kind": "usenet",
            "provider_extra": extra("nzb"),
        }))])
    );

    let torrent =
        search_with(DownloadMode::Torrent, input, [Answer::ok(page(1..2))]).expect("search");
    assert_eq!(
        to_value(&torrent.results).expect("encode"),
        json!([merged(json!({
            "download_url": "https://feed.example.invalid/1.torrent",
            "magnet_url": "magnet:?xt=urn:btih:AAAA",
            "info_hash_v1": "0123456789abcdef0123456789abcdef01234567",
            "seeders": 5,
            "leechers": 6,
            "peers": 11,
            "protocol": "torrent",
            "source_kind": "torrent",
            "provider_extra": extra("torrent"),
        }))])
    );
}

#[test]
fn a_full_json_page_is_followed_by_the_next_one() {
    let input = json!({"query": "", "ids": {"anidb_id": "4321"}, "facet": "anime", "absolute_episode": 14, "limit": 100});
    let response = search_with(
        DownloadMode::Nzb,
        input,
        [Answer::ok(page(0..75)), Answer::ok(page(75..80))],
    )
    .expect("search");
    assert_eq!(response.results.len(), 80);
    assert_eq!(
        requested_urls(),
        [
            "https://feed.example.invalid/json?apikey=synthetic-key&aid=4321&q=14&page=1",
            "https://feed.example.invalid/json?apikey=synthetic-key&aid=4321&q=14&page=2",
        ]
    );
}

#[test]
fn entries_without_the_modes_link_or_a_title_are_left_out() {
    let input = json!({"query": "", "ids": {"anidb_id": "4321"}, "limit": 100});
    let body = format!(
        r#"[{}, {{"title":"No link"}}, {{"title":" ","nzb_url":"https://feed.example.invalid/x.nzb"}}, "text", null]"#,
        entry(1)
    );
    let response = search_with(DownloadMode::Nzb, input, [Answer::ok(body)]).expect("search");
    assert_eq!(response.results.len(), 1);
}

#[test]
fn the_configuration_fields_keep_their_keys_order_and_defaults() {
    let fields: Vec<(String, bool, Option<String>)> = config_fields()
        .into_iter()
        .map(|field| (field.key, field.required, field.default_value))
        .collect();
    assert_eq!(
        fields,
        [
            (
                "base_url".to_string(),
                true,
                Some("https://feed.animetosho.net".to_string())
            ),
            ("api_key".to_string(), false, None),
            ("download_mode".to_string(), false, Some("nzb".to_string())),
            ("additional_params".to_string(), false, None),
        ]
    );
}
