//! What this plugin sends to AniNZB and what it makes of the answers, end to
//! end through its own handler.

use newznab_common::test_host::{self, Answer, plugin_error, requested_urls, requests, run};
use serde_json::{Value, json, to_value};

use super::*;

fn search_with(input: Value, answer: Answer) -> Result<SearchResponse, PluginError> {
    test_host::script(&[], [answer]);
    let request = serde_json::from_value(input).expect("search request");
    run(search(request)).map_err(|error| plugin_error(&error))
}

fn json_answer(body: &str) -> Answer {
    Answer::ok(body).header("Content-Type", "application/json")
}

const NOTHING: &str = r#"{"total_count":0,"items":[]}"#;

#[test]
fn each_kind_of_search_asks_by_id_then_by_name() {
    let cases = [
        (
            json!({"query": "Synthetic Show", "limit": 50}),
            vec!["name=Synthetic+Show", "filename=Synthetic+Show"],
        ),
        (
            json!({"query": "Synthetic Show", "ids": {"tvdb_id": "12345"}, "facet": "series", "season": 1, "episode": 2, "limit": 100}),
            vec![
                "tvdb=12345&season=1&episode=2",
                "name=Synthetic+Show&season=1&episode=2",
                "filename=Synthetic+Show&season=1&episode=2",
            ],
        ),
    ];
    for (input, expected) in cases {
        search_with(input, json_answer(NOTHING)).expect("search");
        let expected: Vec<String> = expected
            .into_iter()
            .map(|query| format!("https://api.aninzb.moe/?{query}"))
            .collect();
        assert_eq!(requested_urls(), expected);
        for request in requests() {
            let headers: Vec<(&str, &str)> = request
                .headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            assert_eq!(
                headers,
                [("Accept", "application/json"), ("User-Agent", USER_AGENT)]
            );
        }
    }
}

#[test]
fn a_movie_search_asks_nothing() {
    let response = search_with(
        json!({"query": "Synthetic Movie", "facet": "movie", "limit": 50}),
        json_answer(NOTHING),
    )
    .expect("search");
    assert!(response.results.is_empty());
    assert!(requested_urls().is_empty());
}

#[test]
fn an_item_found_by_two_queries_is_reported_once_with_every_fact() {
    let body = r#"{"total_count":1,"items":[{"source":"release","id":7,"filename":"[Group] Synthetic - 02 (1080p).mkv","anidb":4321,"series_name":["Synthetic Show"],"episode":2,"season":1,"tvdb":"12345","size":1000,"group":"Group","date":1766225472,"nzb":"https://api.aninzb.moe/nzb/7","poster":"p","subtitles":["eng"]}]}"#;
    let response = search_with(
        json!({"query": "Synthetic Show", "limit": 50}),
        json_answer(body),
    )
    .expect("search");
    assert_eq!(requested_urls().len(), 2);
    assert_eq!(
        to_value(&response.results).expect("encode"),
        json!([{
            "title": "[Group] Synthetic - 02 (1080p).mkv",
            "guid": "aninzb:release:7",
            "link": "https://api.aninzb.moe/nzb/7",
            "download_url": "https://api.aninzb.moe/nzb/7",
            "published_at": "2025-12-20T10:11:12Z",
            "size_bytes": 1000,
            "protocol": "usenet",
            "source_kind": "usenet",
            "categories": ["5070"],
            "provider_categories": ["TV/Anime"],
            "external_ids": {"anidb_id": "4321", "tvdb_id": "12345"},
            "provider_extra": {
                "api_item_id": 7,
                "source": "release",
                "episode": 2.0,
                "season": 1,
                "group": "Group",
                "poster": "p",
                "series_names": ["Synthetic Show"],
                "subtitles": ["eng"],
            },
        }])
    );
}

#[test]
fn an_unreadable_answer_is_an_error() {
    let error = search_with(
        json!({"query": "Synthetic Show", "limit": 50}),
        Answer::ok("<html><body>Maintenance</body></html>"),
    )
    .expect_err("unreadable");
    assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_RESPONSE));
}

#[test]
fn the_configuration_has_only_the_retired_address() {
    let ProviderDescriptor::Indexer(indexer) = build_descriptor().provider else {
        panic!("expected indexer descriptor");
    };
    let keys: Vec<&str> = indexer
        .config_fields
        .iter()
        .map(|field| field.key.as_str())
        .collect();
    assert_eq!(keys, ["base_url"]);
}
