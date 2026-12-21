//! What this plugin sends to ameNZB and what it makes of the answers, end to
//! end through its own handlers.

use newznab_common::test_host::{
    self, Answer, CAPABILITIES, plugin_error, requested_urls, run, set_capabilities,
};
use serde_json::{Value, json, to_value};

use super::*;

const CONFIG: &[(&str, &str)] = &[
    ("base_url", "https://nab.example.invalid"),
    ("api_key", "synthetic-key-0123"),
];

fn feed(items: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/"><channel><title>Synthetic</title>{items}</channel></rss>"#
    )
}

fn search_with(
    input: Value,
    answer: Answer,
) -> Result<SearchResponse, scryer_plugin_pdk::PluginError> {
    test_host::script(CONFIG, [answer]);
    set_capabilities(Answer::ok(CAPABILITIES));
    let request = serde_json::from_value(input).expect("search request");
    run(search(request)).map_err(|error| plugin_error(&error))
}

#[test]
fn a_text_search_reads_capabilities_and_stays_in_the_anime_category() {
    search_with(
        json!({"query": "Synthetic Show", "limit": 50}),
        Answer::ok(feed("")),
    )
    .expect("search");
    assert_eq!(
        requested_urls(),
        [
            "https://nab.example.invalid/api?t=caps&apikey=synthetic-key-0123",
            "https://nab.example.invalid/api?apikey=synthetic-key-0123&cat=5070&extended=1&limit=50&offset=0&q=Synthetic+Show&t=search",
        ]
    );
    assert_eq!(test_host::slept_ms(), 250);
}

#[test]
fn an_exact_id_goes_out_alone_without_capabilities() {
    search_with(
        json!({"query": "Synthetic Show", "ids": {"anidb_id": "4321"}, "facet": "anime", "season": 1, "absolute_episode": 14, "limit": 50}),
        Answer::ok(feed("")),
    )
    .expect("search");
    assert_eq!(
        requested_urls(),
        [
            "https://nab.example.invalid/api?anime_id=4321&apikey=synthetic-key-0123&cat=5070&ep=14&extended=1&limit=50&offset=0&season=1&t=search"
        ]
    );

    let hash = "0123456789abcdef0123456789abcdef01234567";
    search_with(
        json!({"query": "Synthetic Show", "ids": {"info_hash": hash}, "limit": 50}),
        Answer::ok(feed("")),
    )
    .expect("search");
    assert_eq!(
        requested_urls(),
        [format!(
            "https://nab.example.invalid/api?apikey=synthetic-key-0123&cat=5070&extended=1&info_hash={hash}&limit=50&offset=0&t=search"
        )]
    );
}

#[test]
fn an_item_keeps_its_facts_and_the_answer_carries_the_request_allowance() {
    let response = search_with(
        json!({"query": "Synthetic Show", "limit": 50}),
        Answer::ok(feed(
            r#"<item><title>Synthetic.Show.S01E02</title><guid>https://nab.example.invalid/details/1</guid><link>https://nab.example.invalid/get/1.nzb</link><pubDate>Sat, 20 Dec 2025 10:11:12 +0000</pubDate><enclosure url="https://nab.example.invalid/get/1.nzb" length="1000" type="application/x-nzb"/><newznab:attr name="grabs" value="7"/></item>"#,
        )),
    )
    .expect("search");
    assert_eq!(response.api_max, Some(450));
    assert_eq!(response.results.len(), 1);
    let result = to_value(&response.results[0]).expect("encode");
    assert_eq!(result["title"], "Synthetic.Show.S01E02");
    assert_eq!(result["guid"], "https://nab.example.invalid/details/1");
    assert_eq!(
        result["download_url"],
        "https://nab.example.invalid/get/1.nzb"
    );
    assert_eq!(result["published_at"], "Sat, 20 Dec 2025 10:11:12 +0000");
    assert_eq!(result["size_bytes"], 1000);
    assert_eq!(result["grabs"], 7);
}

#[test]
fn provider_errors_reach_the_host_classified() {
    let cases = [
        (
            r#"<error code="100" description="Incorrect user credentials"/>"#,
            codes::INVALID_API_KEY,
        ),
        (
            r#"{"error":{"@attributes":{"code":"100","description":"Incorrect user credentials"}}}"#,
            codes::INVALID_API_KEY,
        ),
        (
            r#"<error code="429" description="Request limit reached"/>"#,
            codes::QUOTA_EXCEEDED,
        ),
        (
            "<html><body>Maintenance</body></html>",
            codes::INVALID_RESPONSE,
        ),
    ];
    for (body, expected) in cases {
        for ids in [json!({}), json!({"anidb_id": "4321"})] {
            let error = search_with(
                json!({"query": "Synthetic Show", "ids": ids, "limit": 50}),
                Answer::ok(body),
            )
            .expect_err("an error");
            assert_eq!(
                error.code,
                scryer_plugin_sdk::PluginErrorCode::from(expected),
                "{body}"
            );
        }
    }
}

#[test]
fn the_configuration_asks_for_the_address_and_the_key_only() {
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
                Some("https://amenzb.moe".to_string())
            ),
            ("api_key".to_string(), true, None),
        ]
    );
}
