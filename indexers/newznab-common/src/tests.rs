//! The adapter runs the engine against the PDK's installed host.

use super::test_host::{answer, requested_urls, run};
use super::*;

const CONFIG: &[(&str, &str)] = &[
    ("base_url", " https://feed.example.invalid "),
    ("api_key", "fake-key-0123456789"),
];

#[test]
fn a_provider_search_reads_the_host_configuration_and_feed() {
    answer(
        CONFIG,
        200,
        r#"<rss><channel><item><title>Synthetic.Title.One</title><guid>one</guid><enclosure url="https://feed.example.invalid/one" length="1000" type="application/x-nzb"/></item></channel></rss>"#,
    );
    let request = SearchRequest {
        query: "Synthetic Title".to_string(),
        limit: 50,
        ..SearchRequest::default()
    };

    let response = run(provider_search(NabProvider::Newznab, &request)).expect("search");

    assert_eq!(response.results.len(), 1);
    assert_eq!(response.results[0].title, "Synthetic.Title.One");
    let urls = requested_urls();
    assert!(!urls.is_empty());
    assert!(
        urls.iter()
            .all(|url| url.starts_with("https://feed.example.invalid/api?")),
        "{urls:?}"
    );
    assert!(
        urls.iter()
            .any(|url| url.contains("apikey=fake-key-0123456789"))
    );
}

#[test]
fn an_engine_error_reaches_the_plugin_classified() {
    answer(
        CONFIG,
        200,
        r#"<?xml version="1.0" encoding="UTF-8"?><error code="100" description="Invalid API Key"/>"#,
    );
    let config = NewznabConfig::from_host().expect("config");
    assert_eq!(config.base_url, "https://feed.example.invalid");
    let request = SearchRequest {
        query: "Synthetic Title".to_string(),
        ..SearchRequest::default()
    };

    let error = run(execute_full_search(
        &config,
        &request,
        extract_base_metadata,
    ))
    .expect_err("the key is rejected");

    let error = scryer_plugin_pdk::error::plugin_error_from(&error);
    assert_eq!(
        error.code,
        PluginErrorCode::from(scryer_plugin_pdk::codes::INVALID_API_KEY)
    );
    assert!(!is_hit_budget_exhausted_error(
        &scryer_plugin_pdk::Error::msg("unrelated")
    ));
}

#[test]
fn an_exhausted_hit_budget_is_recognised_by_type() {
    answer(CONFIG, 200, "");
    let behavior = NewznabHttpBehavior {
        hit_budget: Some(NewznabHitBudget {
            var_key: "synthetic.hits".to_string(),
            hourly_limit: 1,
            daily_limit: 1,
        }),
        ..NewznabHttpBehavior::default()
    };

    reserve_hit_budget_uses(&behavior, 1).expect("first use fits");
    let error = reserve_hit_budget_uses(&behavior, 1).expect_err("the budget is spent");

    assert!(is_hit_budget_exhausted_error(&error));
    assert_eq!(
        hit_budget_snapshot(&behavior)
            .expect("snapshot")
            .map(|snapshot| snapshot.exhausted()),
        Some(true)
    );
}
