//! What this plugin sends to a Newznab service and what it makes of the
//! answers, end to end through its own handlers.

use newznab_common::test_host::{
    self, Answer, CAPABILITIES, plugin_error, requested_urls, requests, run, set_capabilities,
};
use scryer_plugin_pdk::runtime::HostError;
use serde_json::{Value, json, to_value};

use super::*;

const CONFIG: &[(&str, &str)] = &[
    ("base_url", "https://nab.example.invalid"),
    ("api_key", "synthetic-key-0123"),
];

const EMPTY_FEED: &str = "<rss><channel></channel></rss>";

fn feed(items: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/"><channel><title>Synthetic</title>{items}</channel></rss>"#
    )
}

/// An item named `name` whose `<newznab:attr>` children are `attributes`.
fn item(name: &str, attributes: &[(&str, &str)]) -> String {
    let attributes: String = attributes
        .iter()
        .map(|(name, value)| format!(r#"<newznab:attr name="{name}" value="{value}"/>"#))
        .collect();
    format!(
        r#"<item><title>Synthetic.{name}</title><guid>https://nab.example.invalid/details/{name}</guid><link>https://nab.example.invalid/get/{name}.nzb</link><enclosure url="https://nab.example.invalid/get/{name}.nzb" length="1000" type="application/x-nzb"/>{attributes}</item>"#
    )
}

fn request(value: Value) -> SearchRequest {
    serde_json::from_value(value).expect("search request")
}

fn text_request() -> SearchRequest {
    request(json!({"query": "Synthetic Show", "limit": 50}))
}

/// Search with `answers` following a full capabilities document.
fn search_with(
    request: SearchRequest,
    answers: impl IntoIterator<Item = Answer>,
) -> Result<SearchResponse, scryer_plugin_pdk::PluginError> {
    test_host::script(CONFIG, answers);
    set_capabilities(Answer::ok(CAPABILITIES));
    run(search(request)).map_err(|error| plugin_error(&error))
}

/// The one result of a text search answered with `body`.
fn only_result(body: &str) -> Value {
    let mut response = search_with(text_request(), [Answer::ok(body)]).expect("search");
    assert_eq!(response.results.len(), 1);
    to_value(response.results.remove(0)).expect("encode")
}

#[test]
fn a_text_search_reads_capabilities_then_sends_the_key_in_the_query() {
    search_with(text_request(), [Answer::ok(EMPTY_FEED)]).expect("search");

    assert_eq!(
        requested_urls(),
        [
            "https://nab.example.invalid/api?t=caps&apikey=synthetic-key-0123",
            "https://nab.example.invalid/api?apikey=synthetic-key-0123&extended=1&limit=50&offset=0&q=Synthetic+Show&t=search",
        ]
    );
    // Request starts are spaced by the default interval.
    assert_eq!(test_host::slept_ms(), 500);

    let sent = requests();
    let common = [
        ("Accept-Encoding", "gzip"),
        ("Accept-Language", "en-US,en;q=0.9"),
        ("Cache-Control", "no-cache"),
        ("Pragma", "no-cache"),
        (
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36",
        ),
    ];
    for (request, accept) in sent.iter().zip([
        "application/rss+xml, application/xml, text/xml",
        "application/json, application/xml, */*; q=0.8",
    ]) {
        let headers: Vec<(&str, &str)> = request
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let expected: Vec<(&str, &str)> =
            std::iter::once(("Accept", accept)).chain(common).collect();
        assert_eq!(headers, expected);
        assert_eq!(request.method.as_deref(), Some("GET"));
        assert!(request.body.is_empty());
    }
}

#[test]
fn each_kind_of_search_sends_its_own_parameters() {
    let cases = [
        (
            json!({"query": "Synthetic Show", "ids": {"tvdb_id": "12345"}, "facet": "series", "season": 1, "episode": 2, "limit": 100, "categories": ["5030", "5040"]}),
            vec![
                "apikey=synthetic-key-0123&cat=5030%2C5040&ep=2&extended=1&limit=100&offset=0&season=1&t=tvsearch&tvdbid=12345",
                // Nothing was found by id, so the name is tried without it.
                "apikey=synthetic-key-0123&cat=5030%2C5040&ep=2&extended=1&limit=100&offset=0&q=Synthetic+Show&season=1&t=tvsearch",
            ],
        ),
        (
            json!({"query": "Synthetic Movie 2024", "ids": {"imdb_id": "tt0111111", "tmdb_id": "77"}, "facet": "movie", "limit": 100, "categories": ["2000"]}),
            vec![
                "apikey=synthetic-key-0123&cat=2000&extended=1&imdbid=0111111&limit=100&offset=0&t=movie&tmdbid=77",
                "apikey=synthetic-key-0123&cat=2000&extended=1&limit=100&offset=0&q=Synthetic+Movie+2024&t=search",
            ],
        ),
        (
            json!({"query": "", "limit": 100, "categories": ["5030", "2040"], "context": {"search_origin": "rss"}}),
            vec![
                "t=movie&apikey=synthetic-key-0123&extended=1&limit=100&cat=5030%2C2040",
                "t=tvsearch&apikey=synthetic-key-0123&extended=1&limit=100&cat=5030%2C2040",
            ],
        ),
    ];
    for (input, expected) in cases {
        search_with(request(input.clone()), [Answer::ok(EMPTY_FEED)]).expect("search");
        let sent: Vec<String> = requested_urls()
            .into_iter()
            .skip(1)
            .map(|url| {
                url.strip_prefix("https://nab.example.invalid/api?")
                    .expect("the configured endpoint")
                    .to_string()
            })
            .collect();
        assert_eq!(sent, expected, "{input}");
    }
}

#[test]
fn a_raw_nab_search_skips_capabilities_and_cannot_override_the_key() {
    let raw = json!({"query": "Synthetic", "limit": 100, "nab": {"operation": "tv", "parameters": {"tvdbid": "12345", "season": "1"}}});
    search_with(request(raw), [Answer::ok(EMPTY_FEED)]).expect("search");
    assert_eq!(
        requested_urls(),
        [
            "https://nab.example.invalid/api?apikey=synthetic-key-0123&extended=1&limit=100&offset=0&q=Synthetic&season=1&t=tvsearch&tvdbid=12345"
        ]
    );

    let raw = json!({"query": "Synthetic", "limit": 100, "nab": {"operation": "search", "parameters": {"apikey": "x"}}});
    let error = search_with(request(raw), [Answer::ok(EMPTY_FEED)]).expect_err("refused");
    assert_eq!(error.code, PluginErrorCode::Permanent);
    assert!(requested_urls().is_empty());
}

#[test]
fn configured_path_parameters_and_interval_reach_the_request() {
    test_host::script(
        &[
            ("base_url", " https://nab.example.invalid/sub/ "),
            ("api_key", " a b&c "),
            ("api_path", "papi"),
            ("additional_params", "?foo=bar&dl=1"),
            ("request_interval_ms", "1500"),
        ],
        [Answer::ok(EMPTY_FEED)],
    );
    set_capabilities(Answer::ok(CAPABILITIES));
    run(search(text_request())).expect("search");

    assert_eq!(
        requested_urls(),
        [
            "https://nab.example.invalid/sub/papi?t=caps&apikey=a+b%26c",
            "https://nab.example.invalid/sub/papi?apikey=a+b%26c&dl=1&extended=1&foo=bar&limit=50&offset=0&q=Synthetic+Show&t=search",
        ]
    );
    assert_eq!(test_host::slept_ms(), 1500);
}

#[test]
fn an_xml_item_keeps_every_reported_fact() {
    let body = feed(
        r#"<item><title>Law &amp; Order S01E02 &#233;</title><guid isPermaLink="true">https://nab.example.invalid/details/1</guid><link>https://nab.example.invalid/get/1.nzb?a=1&amp;b=2</link><comments>https://nab.example.invalid/details/1#comments</comments><pubDate>Sat, 20 Dec 2025 10:11:12 +0000</pubDate><category>TV &gt; HD</category><enclosure url="https://nab.example.invalid/get/1.nzb?a=1&amp;b=2" length="1000" type="application/x-nzb"/><newznab:attr name="category" value="5000"/><newznab:attr name="category" value="5040"/><newznab:attr name="grabs" value="1,234"/><newznab:attr name="files" value="45"/><newznab:attr name="tvdbid" value="12345"/><newznab:attr name="language" value="English - French"/><newznab:attr name="subs" value="English, Spanish"/><newznab:attr name="genre" value="Drama, Comedy"/><newznab:attr name="year" value="2024"/></item>"#,
    );
    let mut result = only_result(&body);
    let attributes = result
        .as_object_mut()
        .expect("object")
        .remove("attributes")
        .expect("attributes");

    assert_eq!(
        result,
        json!({
            "title": "Law & Order S01E02 é",
            "guid": "https://nab.example.invalid/details/1",
            "link": "https://nab.example.invalid/get/1.nzb?a=1&b=2",
            "download_url": "https://nab.example.invalid/get/1.nzb?a=1&b=2",
            "info_url": "https://nab.example.invalid/details/1",
            "published_at": "Sat, 20 Dec 2025 10:11:12 +0000",
            "size_bytes": 1000,
            "grabs": 1234,
            "languages": ["English", "French"],
            "subtitles": ["English", "Spanish"],
            "external_ids": {"tvdb_id": "12345"},
            "provider_extra": {
                "files": 45,
                "provider_categories": ["5000", "5040"],
                "genres": ["Drama", "Comedy"],
                "response_tvdbid": "12345",
                "year": 2024,
            },
        })
    );
    let attributes = attributes.as_array().expect("array");
    let names: Vec<&str> = attributes
        .iter()
        .filter_map(|attribute| attribute["name"].as_str())
        .collect();
    assert_eq!(
        names,
        [
            "category", "category", "category", "grabs", "files", "tvdbid", "language", "subs",
            "genre", "year",
        ]
    );
    assert_eq!(
        attributes[3],
        json!({
            "name": "grabs",
            "namespace": "newznab",
            "namespace_uri": "http://www.newznab.com/DTD/2010/feeds/attributes/",
            "origin": "attribute",
            "value": "1,234",
        })
    );
}

#[test]
fn the_enclosure_size_wins_over_the_size_attribute() {
    let sized = only_result(&feed(&item("one", &[("size", "2000")])));
    assert_eq!(sized["size_bytes"], 1000);

    let bare = r#"<item><title>T</title><guid>g</guid><link>https://nab.example.invalid/x</link><newznab:attr name="size" value="2000"/></item>"#;
    assert_eq!(only_result(&feed(bare))["size_bytes"], 2000);
}

#[test]
fn the_password_attribute_separates_a_flag_from_a_password() {
    let cases = [
        ("0", json!(false), Value::Null),
        ("no", json!(false), Value::Null),
        ("1", json!(true), Value::Null),
        ("yes", json!(true), Value::Null),
        ("secret words", json!(true), json!("secret words")),
        ("", Value::Null, Value::Null),
    ];
    for (value, protected, hint) in cases {
        let result = only_result(&feed(&item("one", &[("password", value)])));
        assert_eq!(result["protected"], protected, "{value:?}");
        assert_eq!(result["password_hint"], hint, "{value:?}");
    }
}

/// One JSON item; `item` is an object there, or a one-element array.
fn json_feed(item: &str) -> String {
    format!(r#"{{"@attributes":{{"version":"2.0"}},"channel":{{"title":"S","item":{item}}}}}"#)
}

const JSON_ITEM: &str = r#"{"title":"Synthetic.Json","guid":"g1","link":"https://nab.example.invalid/get/1.nzb","pubDate":"Sat, 20 Dec 2025 10:11:12 +0000","enclosure":{"@attributes":{"url":"https://nab.example.invalid/get/1.nzb","length":"2000","type":"application/x-nzb"}},"attr":[{"@attributes":{"name":"grabs","value":"7"}},{"@attributes":{"name":"tvdbid","value":"12345"}}]}"#;

#[test]
fn a_json_item_reads_the_same_alone_and_in_an_array() {
    let alone = only_result(&json_feed(JSON_ITEM));
    let listed = only_result(&json_feed(&format!("[{JSON_ITEM}]")));
    assert_eq!(alone, listed);

    assert_eq!(alone["title"], "Synthetic.Json");
    assert_eq!(alone["guid"], "g1");
    assert_eq!(
        alone["download_url"],
        "https://nab.example.invalid/get/1.nzb"
    );
    assert_eq!(alone["published_at"], "Sat, 20 Dec 2025 10:11:12 +0000");
    assert_eq!(alone["size_bytes"], 2000);
    assert_eq!(alone["grabs"], 7);
    assert_eq!(alone["external_ids"], json!({"tvdb_id": "12345"}));
}

#[test]
fn a_provider_error_is_classified_alike_in_xml_and_json() {
    let cases = [
        ("100", "Incorrect user credentials", codes::INVALID_API_KEY),
        ("101", "Account suspended", codes::ACCOUNT_DISABLED),
        ("102", "Insufficient privileges", codes::INVALID_API_KEY),
        ("300", "No such item", codes::ITEM_NOT_FOUND),
        ("429", "Request limit reached", codes::QUOTA_EXCEEDED),
        ("500", "Request limit reached", codes::QUOTA_EXCEEDED),
        ("501", "Download limit reached", codes::QUOTA_EXCEEDED),
    ];
    for (code, description, expected) in cases {
        for body in [
            format!(r#"<?xml version="1.0"?><error code="{code}" description="{description}"/>"#),
            format!(
                r#"{{"error":{{"@attributes":{{"code":"{code}","description":"{description}"}}}}}}"#
            ),
        ] {
            let error =
                search_with(text_request(), [Answer::ok(body.as_str())]).expect_err("an error");
            assert_eq!(error.code, PluginErrorCode::from(expected), "{body}");
        }
    }
    for body in [
        r#"<error code="900" description="Synthetic"/>"#,
        r#"{"error":{"@attributes":{"code":"900","description":"Synthetic"}}}"#,
    ] {
        let error = search_with(text_request(), [Answer::ok(body)]).expect_err("an error");
        assert_eq!(error.code, PluginErrorCode::Temporary, "{body}");
    }
}

#[test]
fn an_unreadable_answer_names_what_was_wrong_with_it() {
    let truncated = feed(&item("one", &[]));
    let truncated = &truncated[..truncated.find("<guid>").expect("guid")];
    let cases = [
        (
            "<html><body>Maintenance</body></html>",
            "unexpected_content_type",
        ),
        ("", "unexpected_content_type"),
        (r#"{"unrelated":1}"#, "invalid_root"),
        (truncated, "malformed_body"),
        (r#"{"channel":{"item":[{"title":"T""#, "malformed_body"),
    ];
    for (body, kind) in cases {
        let error = search_with(text_request(), [Answer::ok(body)]).expect_err("unreadable");
        assert_eq!(
            error.code,
            PluginErrorCode::from(codes::INVALID_RESPONSE),
            "{body}"
        );
        assert_eq!(
            to_value(&error.details).expect("encode"),
            json!({"kind": "indexer_search", "value": {"code": "invalid_response", "kind": kind}}),
            "{body}"
        );
    }
}

#[test]
fn an_empty_feed_is_an_empty_answer() {
    let response = search_with(text_request(), [Answer::ok(EMPTY_FEED)]).expect("search");
    assert_eq!(to_value(response).expect("encode"), json!({"results": []}));
}

#[test]
fn a_long_retry_after_is_handed_to_the_host_without_a_second_attempt() {
    let error = search_with(
        text_request(),
        [Answer::new(429, "slow down").header("Retry-After", "600")],
    )
    .expect_err("throttled");
    assert_eq!(error.code, PluginErrorCode::RateLimited);
    assert_eq!(error.retry_after_seconds, Some(600));
    assert_eq!(
        to_value(&error.details).expect("encode"),
        json!({"kind": "indexer_search", "value": {
            "code": "deferred",
            "reason": "rate_limited",
            "retry_after_seconds": 600,
        }})
    );
    assert_eq!(requested_urls().len(), 2);
}

#[test]
fn a_host_timeout_is_reported_once() {
    let error =
        search_with(text_request(), [Answer::failed(HostError::Timeout)]).expect_err("no answer");
    assert_eq!(
        error.debug_message.as_deref(),
        Some("HTTP request failed: host HTTP request timed out")
    );
}

#[test]
fn a_full_page_offers_a_cursor_that_asks_for_the_next_one() {
    let page = |from: usize, count: usize| {
        feed(
            &(from..from + count)
                .map(|index| item(&format!("p{index}"), &[]))
                .collect::<String>(),
        )
    };
    let request = |cursor: Option<&str>| {
        request(json!({"query": "Synthetic Show", "limit": 100, "page_cursor": cursor}))
    };

    let first = search_with(request(None), [Answer::ok(page(0, 100))]).expect("first page");
    assert_eq!(first.results.len(), 100);
    assert_eq!(first.next_cursor.as_deref(), Some("offset:100"));

    let last = search_with(
        request(first.next_cursor.as_deref()),
        [Answer::ok(page(100, 30))],
    )
    .expect("last page");
    assert_eq!(last.results.len(), 30);
    assert_eq!(last.results[0].title, "Synthetic.p100");
    assert_eq!(last.next_cursor, None);
    assert!(
        requested_urls()
            .iter()
            .any(|url| url.contains("&limit=100&offset=100&"))
    );
}

#[test]
fn the_actions_read_categories_and_test_the_connection() {
    let act = |name: &str| {
        test_host::script(CONFIG, [Answer::ok(feed(&item("one", &[])))]);
        set_capabilities(Answer::ok(CAPABILITIES));
        let response = run(action(PluginActionRequest {
            action: name.to_string(),
            payload: Value::Null,
        }))
        .expect("action");
        response.payload
    };

    assert_eq!(
        act("newznabCategories"),
        json!({"options": [
            {"name": "TV", "value": 5000, "hint": "(5000)"},
            {"name": "HD", "value": 5040, "parentValue": 5000, "hint": "(5040)"},
            {"name": "Anime", "value": 5070, "parentValue": 5000, "hint": "(5070)"},
            {"name": "Movies", "value": 2000, "hint": "(2000)"},
            {"name": "HD", "value": 2040, "parentValue": 2000, "hint": "(2040)"},
        ]})
    );
    assert_eq!(
        act("newznabConnectionTest"),
        json!({"validated": true, "version": 1})
    );
    assert_eq!(
        requested_urls(),
        ["https://nab.example.invalid/api?apikey=synthetic-key-0123&extended=1&limit=1&t=search"]
    );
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
            ("profile_id", false, None),
            ("base_url", false, None),
            ("api_key", false, None),
            ("api_path", false, Some("/api")),
            ("additional_params", false, None),
            ("request_interval_ms", false, Some("500")),
        ]
    );
}
