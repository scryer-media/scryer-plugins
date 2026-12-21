//! What this plugin sends to a Torznab service and what it makes of the
//! answers, end to end through its own handlers.

use newznab_common::test_host::{
    self, Answer, CAPABILITIES, plugin_error, requested_urls, run, set_capabilities,
};
use serde_json::{Value, json, to_value};

use super::*;

const CONFIG: &[(&str, &str)] = &[
    ("base_url", "https://torznab.example.invalid"),
    ("api_key", "synthetic-key-0123"),
];

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

fn feed(items: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel><title>Synthetic</title>{items}</channel></rss>"#
    )
}

fn attributes(attributes: &[(&str, &str)]) -> String {
    attributes
        .iter()
        .map(|(name, value)| format!(r#"<torznab:attr name="{name}" value="{value}"/>"#))
        .collect()
}

fn item(values: &[(&str, &str)]) -> String {
    format!(
        r#"<item><title>Synthetic.Torrent</title><guid>https://torznab.example.invalid/t/1</guid><link>https://torznab.example.invalid/dl/1.torrent</link><pubDate>Sat, 20 Dec 2025 10:11:12 +0000</pubDate><size>1000</size><enclosure url="https://torznab.example.invalid/dl/1.torrent" length="1000" type="application/x-bittorrent"/>{}</item>"#,
        attributes(values)
    )
}

fn search_with(input: Value, body: &str) -> Result<SearchResponse, PluginError> {
    test_host::script(CONFIG, [Answer::ok(body)]);
    set_capabilities(Answer::ok(CAPABILITIES));
    let request = serde_json::from_value(input).expect("search request");
    run(search(request)).map_err(|error| plugin_error(&error))
}

fn only_result(body: &str) -> Value {
    let mut response =
        search_with(json!({"query": "Synthetic Show", "limit": 50}), body).expect("search");
    assert_eq!(response.results.len(), 1);
    to_value(response.results.remove(0)).expect("encode")
}

#[test]
fn searches_send_the_key_and_their_own_parameters() {
    let cases = [
        (
            json!({"query": "Synthetic Show", "limit": 50}),
            "apikey=synthetic-key-0123&extended=1&limit=50&offset=0&q=Synthetic+Show&t=search",
        ),
        (
            json!({"query": "Synthetic Show", "ids": {"tvdb_id": "12345"}, "facet": "series", "season": 1, "episode": 2, "limit": 100, "categories": ["5030"]}),
            "apikey=synthetic-key-0123&cat=5030&ep=2&extended=1&limit=100&offset=0&season=1&t=tvsearch&tvdbid=12345",
        ),
        (
            json!({"query": "Synthetic Movie", "ids": {"imdb_id": "tt0111111"}, "facet": "movie", "limit": 100}),
            "apikey=synthetic-key-0123&extended=1&imdbid=0111111&limit=100&offset=0&t=movie",
        ),
    ];
    for (input, expected) in cases {
        search_with(input.clone(), &feed(&item(&[]))).expect("search");
        assert_eq!(
            requested_urls(),
            [
                "https://torznab.example.invalid/api?t=caps&apikey=synthetic-key-0123".to_string(),
                format!("https://torznab.example.invalid/api?{expected}"),
            ],
            "{input}"
        );
    }
}

#[test]
fn a_torrent_item_keeps_every_reported_fact() {
    let mut result = only_result(&feed(&item(&[
        ("category", "5040"),
        ("seeders", "12"),
        ("peers", "20"),
        ("grabs", "9"),
        ("infohash", &HASH.to_uppercase()),
        ("downloadvolumefactor", "0"),
        ("uploadvolumefactor", "2"),
        ("minimumratio", "1.5"),
        ("minimumseedtime", "172800"),
        ("tag", "internal"),
        ("genre", "Drama, Comedy"),
        ("language", "English - French"),
        ("tvdbid", "12345"),
    ])));
    let sent = result
        .as_object_mut()
        .expect("object")
        .remove("attributes")
        .expect("attributes");
    assert_eq!(sent.as_array().map(Vec::len), Some(13));
    assert_eq!(
        sent[1],
        json!({
            "name": "seeders",
            "namespace": "torznab",
            "namespace_uri": "http://torznab.com/schemas/2015/feed",
            "origin": "attribute",
            "value": "12",
        })
    );

    assert_eq!(
        result,
        json!({
            "title": "Synthetic.Torrent",
            "guid": "https://torznab.example.invalid/t/1",
            "link": "https://torznab.example.invalid/dl/1.torrent",
            "download_url": "https://torznab.example.invalid/dl/1.torrent",
            "published_at": "Sat, 20 Dec 2025 10:11:12 +0000",
            "size_bytes": 1000,
            "grabs": 9,
            "seeders": 12,
            "peers": 20,
            "leechers": 8,
            "info_hash_v1": HASH,
            "download_volume_factor": 0.0,
            "upload_volume_factor": 2.0,
            "minimum_seed_ratio": 1.5,
            "minimum_seed_time_minutes": 2880,
            "indexer_flags": ["freeleech", "doubleupload", "internal"],
            "languages": ["English", "French"],
            "external_ids": {"tvdb_id": "12345"},
            "provider_extra": {
                "enclosure_type": "application/x-bittorrent",
                "seeders": 12,
                "peers": 20,
                "leechers": 8,
                "info_hash": HASH,
                "downloadvolumefactor": 0.0,
                "uploadvolumefactor": 2.0,
                "minimumratio": 1.5,
                "minimumseedtime": 172800,
                "tags": ["internal"],
                "freeleech": true,
                "provider_categories": ["5040"],
                "genres": ["Drama", "Comedy"],
                "response_tvdbid": "12345",
            },
        })
    );
}

#[test]
fn a_magnet_only_item_offers_its_magnet_and_no_file() {
    let magnet = format!("magnet:?xt=urn:btih:{HASH}");
    let result = only_result(&feed(&format!(
        "<item><title>T</title><guid>g</guid>{}</item>",
        attributes(&[("magneturl", &magnet)])
    )));
    assert_eq!(result["magnet_url"], json!(magnet));
    assert_eq!(result["download_url"], Value::Null);
}

#[test]
fn peers_and_leechers_complete_each_other() {
    let leechers_given = only_result(&feed(&item(&[("seeders", "5"), ("leechers", "3")])));
    assert_eq!(leechers_given["peers"], 8);
    let peers_given = only_result(&feed(&item(&[("seeders", "5"), ("peers", "7")])));
    assert_eq!(peers_given["leechers"], 2);
}

#[test]
fn a_password_attribute_marks_the_release_protected() {
    let result = only_result(&feed(&item(&[("password", "1")])));
    assert_eq!(result["protected"], true);
    assert_eq!(result["password_hint"], Value::Null);
}

#[test]
fn a_provider_error_and_a_login_page_are_told_apart() {
    let input = json!({"query": "Synthetic Show", "limit": 50});
    let error = search_with(
        input.clone(),
        r#"<error code="429" description="Request limit reached"/>"#,
    )
    .expect_err("an error");
    assert_eq!(error.code, PluginErrorCode::from(codes::QUOTA_EXCEEDED));

    let error = search_with(input, "<!DOCTYPE html><html><body>Login</body></html>")
        .expect_err("a login page");
    assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_RESPONSE));
}

#[test]
fn the_configuration_fields_keep_their_keys_order_and_defaults() {
    let ProviderDescriptor::Indexer(indexer) = build_descriptor().provider else {
        panic!("expected indexer descriptor");
    };
    let fields: Vec<(&str, bool, Option<&str>)> = indexer
        .config_fields
        .iter()
        .map(|field| {
            (
                field.key.as_str(),
                field.required,
                field.default_value.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        fields,
        [
            ("base_url", true, None),
            ("api_key", false, None),
            ("api_path", false, Some("/api")),
            ("additional_params", false, None),
            ("request_interval_ms", false, Some("500")),
        ]
    );
}
