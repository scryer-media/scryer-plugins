//! A scripted component host for tests: a plugin's own handlers run end to end
//! without a network.
//!
//! Each test's settings, answers and state live on the test's own thread, so
//! tests do not see one another.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use scryer_plugin_pdk::log::LogLevel;
use scryer_plugin_pdk::runtime::{
    HostError, HostRuntime, PluginHttpFieldsResponse, PluginHttpRequest, install_host_runtime,
};

/// Monotonic time when a script starts.
const START_MS: u64 = 1_000_000;

/// The wall clock every test reads.
pub const WALL_NOW_MS: u64 = 1_700_000_000_000;

/// A capabilities document offering text, series and movie searches by id.
pub const CAPABILITIES: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<caps>
  <limits max="100" default="100"/>
  <searching>
    <search available="yes" supportedParams="q"/>
    <tv-search available="yes" supportedParams="q,tvdbid,season,ep"/>
    <movie-search available="yes" supportedParams="q,imdbid,tmdbid"/>
  </searching>
  <categories>
    <category id="5000" name="TV"><subcat id="5040" name="HD"/><subcat id="5070" name="Anime"/></category>
    <category id="2000" name="Movies"><subcat id="2040" name="HD"/></category>
  </categories>
</caps>"#;

/// One scripted HTTP answer.
#[derive(Clone, Debug)]
pub struct Answer(Result<PluginHttpFieldsResponse, HostError>);

impl Answer {
    /// An answer with `status` and `body` and no headers.
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self(Ok(PluginHttpFieldsResponse {
            status,
            headers: Vec::new(),
            body: body.into(),
        }))
    }

    /// A 200 answer.
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self::new(200, body)
    }

    /// A request the host could not complete.
    pub fn failed(error: HostError) -> Self {
        Self(Err(error))
    }

    /// The same answer with one more header, its name in lower case as the
    /// host reports it.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        if let Ok(response) = &mut self.0 {
            response
                .headers
                .push((name.to_ascii_lowercase(), value.to_string()));
        }
        self
    }
}

#[derive(Default)]
struct Script {
    config: HashMap<String, String>,
    profile: Option<Vec<u8>>,
    /// The answer to a capabilities request; without one it takes the next
    /// answer like any other request.
    capabilities: Option<Answer>,
    /// Answers in the order they are given; the last one repeats.
    answers: VecDeque<Answer>,
    requests: Vec<PluginHttpRequest>,
    state: HashMap<String, Vec<u8>>,
    /// Monotonic time; a sleep advances it by exactly its duration.
    now_ms: u64,
}

thread_local! {
    static SCRIPT: RefCell<Script> = RefCell::new(Script::default());
}

struct ScriptedHost;

static HOST: ScriptedHost = ScriptedHost;

impl HostRuntime for ScriptedHost {
    fn http_fields(
        &self,
        request: PluginHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<PluginHttpFieldsResponse, HostError>> + '_>> {
        Box::pin(async move {
            SCRIPT.with(|script| {
                let mut script = script.borrow_mut();
                let capabilities = request
                    .url
                    .contains("t=caps")
                    .then(|| script.capabilities.clone())
                    .flatten();
                script.requests.push(request);
                let answer = if capabilities.is_some() {
                    capabilities
                } else if script.answers.len() > 1 {
                    script.answers.pop_front()
                } else {
                    script.answers.front().cloned()
                };
                answer.map_or(Err(HostError::Transport), |answer| answer.0)
            })
        })
    }

    fn sleep(&self, duration_ms: u64) -> Pin<Box<dyn Future<Output = ()> + '_>> {
        SCRIPT.with(|script| {
            let mut script = script.borrow_mut();
            script.now_ms = script.now_ms.saturating_add(duration_ms);
        });
        Box::pin(async {})
    }

    fn monotonic_now_ms(&self) -> u64 {
        SCRIPT.with(|script| script.borrow().now_ms)
    }

    fn operation_deadline_monotonic_ms(&self) -> u64 {
        u64::MAX
    }

    fn wall_now_ms(&self) -> u64 {
        WALL_NOW_MS
    }

    fn config_get(&self, key: &str) -> Option<String> {
        SCRIPT.with(|script| script.borrow().config.get(key).cloned())
    }

    fn provider_profile_bytes(&self) -> Option<Vec<u8>> {
        SCRIPT.with(|script| script.borrow().profile.clone())
    }

    fn state_get(&self, key: &str) -> Option<Vec<u8>> {
        SCRIPT.with(|script| script.borrow().state.get(key).cloned())
    }

    fn state_cas(&self, key: &str, expected: Option<&[u8]>, replacement: Option<&[u8]>) -> bool {
        SCRIPT.with(|script| {
            let mut script = script.borrow_mut();
            if script.state.get(key).map(Vec::as_slice) != expected {
                return false;
            }
            match replacement {
                Some(value) => script.state.insert(key.to_string(), value.to_vec()),
                None => script.state.remove(key),
            };
            true
        })
    }

    fn log(&self, _level: LogLevel, _message: &str) {}
}

/// Start a new script on this thread: serve `config` as the instance settings
/// and `answers` in order, repeating the last one.
pub fn script(config: &[(&str, &str)], answers: impl IntoIterator<Item = Answer>) {
    install_host_runtime(&HOST);
    SCRIPT.with(|script| {
        *script.borrow_mut() = Script {
            config: config
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            answers: answers.into_iter().collect(),
            now_ms: START_MS,
            ..Script::default()
        }
    });
}

/// Start a script that answers every request with `status` and `body`.
pub fn answer(config: &[(&str, &str)], status: u16, body: &str) {
    script(config, [Answer::new(status, body)]);
}

/// Serve `profile` as the running script's provider profile.
pub fn set_provider_profile(profile: &serde_json::Value) {
    SCRIPT.with(|script| script.borrow_mut().profile = Some(profile.to_string().into_bytes()));
}

/// Answer the running script's capabilities requests with `answer`, apart from
/// the ordered answers.
pub fn set_capabilities(answer: Answer) {
    SCRIPT.with(|script| script.borrow_mut().capabilities = Some(answer));
}

/// Every request sent since the script started.
pub fn requests() -> Vec<PluginHttpRequest> {
    SCRIPT.with(|script| script.borrow().requests.clone())
}

/// The URL of every request sent since the script started.
pub fn requested_urls() -> Vec<String> {
    requests().into_iter().map(|request| request.url).collect()
}

/// The error a handler returned, as the host receives it.
pub fn plugin_error(error: &scryer_plugin_pdk::Error) -> scryer_plugin_pdk::PluginError {
    scryer_plugin_pdk::error::plugin_error_from(error)
}

/// How long the plugin slept since the script started.
pub fn slept_ms() -> u64 {
    SCRIPT.with(|script| script.borrow().now_ms.saturating_sub(START_MS))
}

/// Drive `future` to completion; the scripted host never suspends.
pub fn run<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("the scripted host never suspends"),
    }
}
