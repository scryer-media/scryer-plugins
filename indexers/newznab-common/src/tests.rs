//! The adapter runs the engine against the PDK's installed host: each test
//! installs a host whose answers live on the test's own thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use scryer_plugin_pdk::runtime::{
    HostError, HostRuntime, PluginHttpFieldsResponse, PluginHttpRequest, install_host_runtime,
};

use super::*;

#[derive(Default)]
struct Canned {
    config: HashMap<String, String>,
    status: u16,
    body: String,
    urls: Vec<String>,
    state: HashMap<String, Vec<u8>>,
    /// Monotonic time; a sleep advances it by exactly its duration.
    now_ms: u64,
}

thread_local! {
    static CANNED: RefCell<Canned> = RefCell::new(Canned::default());
}

struct CannedHost;

static HOST: CannedHost = CannedHost;

impl HostRuntime for CannedHost {
    fn http_fields(
        &self,
        request: PluginHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<PluginHttpFieldsResponse, HostError>> + '_>> {
        Box::pin(async move {
            CANNED.with(|canned| {
                let mut canned = canned.borrow_mut();
                canned.urls.push(request.url);
                Ok(PluginHttpFieldsResponse {
                    status: canned.status,
                    headers: Vec::new(),
                    body: canned.body.clone().into_bytes(),
                })
            })
        })
    }

    fn sleep(&self, duration_ms: u64) -> Pin<Box<dyn Future<Output = ()> + '_>> {
        CANNED.with(|canned| {
            let mut canned = canned.borrow_mut();
            canned.now_ms = canned.now_ms.saturating_add(duration_ms);
        });
        Box::pin(async {})
    }

    fn monotonic_now_ms(&self) -> u64 {
        CANNED.with(|canned| canned.borrow().now_ms)
    }

    fn operation_deadline_monotonic_ms(&self) -> u64 {
        u64::MAX
    }

    fn wall_now_ms(&self) -> u64 {
        1_700_000_000_000
    }

    fn config_get(&self, key: &str) -> Option<String> {
        CANNED.with(|canned| canned.borrow().config.get(key).cloned())
    }

    fn provider_profile_bytes(&self) -> Option<Vec<u8>> {
        None
    }

    fn state_get(&self, key: &str) -> Option<Vec<u8>> {
        CANNED.with(|canned| canned.borrow().state.get(key).cloned())
    }

    fn state_cas(&self, key: &str, expected: Option<&[u8]>, replacement: Option<&[u8]>) -> bool {
        CANNED.with(|canned| {
            let mut canned = canned.borrow_mut();
            if canned.state.get(key).map(Vec::as_slice) != expected {
                return false;
            }
            match replacement {
                Some(value) => canned.state.insert(key.to_string(), value.to_vec()),
                None => canned.state.remove(key),
            };
            true
        })
    }

    fn log(&self, _level: LogLevel, _message: &str) {}
}

fn answer(config: &[(&str, &str)], status: u16, body: &str) {
    install_host_runtime(&HOST);
    CANNED.with(|canned| {
        *canned.borrow_mut() = Canned {
            config: config
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            status,
            body: body.to_string(),
            now_ms: 1_000_000,
            ..Canned::default()
        }
    });
}

fn requested_urls() -> Vec<String> {
    CANNED.with(|canned| canned.borrow().urls.clone())
}

/// Drive `future` to completion; the canned host never suspends.
fn run<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("the canned host never suspends"),
    }
}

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
