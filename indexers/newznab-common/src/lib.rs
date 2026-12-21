//! Newznab and Torznab support for Scryer indexer plugins.
//!
//! The protocol engine is `scryer-nab`, the same engine Scryer runs in process
//! for its built-in indexers. This crate runs it against the component host
//! the plugin is loaded into and keeps the call shapes plugins already use:
//! each operation builds a [`PluginHost`] context over the PDK's imports and
//! hands the engine's typed errors back as PDK errors.

use std::cell::OnceCell;

use scryer_nab::{InvalidProviderProfile, NabContext, NabError, TransportError};
use scryer_plugin_pdk::component::{self, HostError, structured_plugin_error};
use scryer_plugin_pdk::log::LogLevel;

#[cfg(any(test, feature = "test-host"))]
pub mod test_host;

pub use scryer_nab::providers::NabProvider;
pub use scryer_nab::{
    Capabilities, ConditionOp, ConfigFieldDef, ConfigFieldRole, ConfigFieldType, ExtractedMetadata,
    FieldCondition, IndexerCategoryModel, IndexerCategoryValueKind, IndexerDescriptor,
    IndexerFeedMode, IndexerLimitCapabilities, IndexerProtocol, IndexerResponseFeatures,
    IndexerSearchIncompleteReason, IndexerSearchInput, IndexerSearchInvalidResponseKind,
    IndexerSearchPluginError, IndexerSourceKind, IndexerTorrentCapabilities, MetadataExtractor,
    NEWZNAB_MAX_PAGE_SIZE, NewznabConfig, NewznabHitBudget, NewznabHitBudgetSnapshot,
    NewznabHttpBehavior, PasswordMetadataClassification, PluginActionRequest, PluginActionResponse,
    PluginDescriptor, PluginError, PluginErrorCode, PluginErrorDetails, PluginNewznabProfile,
    PluginReleaseAttribute, PluginReleaseAttributeOrigin, PluginResult, PluginRssCatchUp,
    PluginSearchOrigin, PluginSearchQueryKind, PluginSearchSubjectKind, ProviderDescriptor,
    SDK_VERSION, ScoringPolicy, SearchRequest, SearchResponse, SearchResult,
    classify_password_metadata, current_sdk_constraint, encode_request_parameters,
    extract_base_metadata, extract_profile_metadata, retain_movie_identity_matches,
    standard_config_fields,
};

/// The error plugins receive from this crate.
pub type Error = scryer_plugin_pdk::Error;

/// The component host one engine operation runs against.
///
/// Everything is read through the PDK's imports for the configured indexer
/// this component instance serves; the provider profile is decoded once per
/// operation, on first use.
#[derive(Default)]
pub struct PluginHost {
    profile: OnceCell<Result<Option<PluginNewznabProfile>, InvalidProviderProfile>>,
}

impl PluginHost {
    pub fn new() -> Self {
        Self::default()
    }
}

fn transport_error(error: HostError) -> TransportError {
    match error {
        HostError::InvalidRequest => TransportError::InvalidRequest,
        HostError::ForbiddenOrigin => TransportError::ForbiddenOrigin,
        HostError::Timeout => TransportError::Timeout,
        HostError::Cancelled => TransportError::Cancelled,
        HostError::ResponseTooLarge => TransportError::ResponseTooLarge,
        HostError::Capacity => TransportError::Capacity,
        HostError::Transport => TransportError::Transport,
    }
}

fn log_level(level: scryer_nab::LogLevel) -> LogLevel {
    match level {
        scryer_nab::LogLevel::Trace => LogLevel::Trace,
        scryer_nab::LogLevel::Debug => LogLevel::Debug,
        scryer_nab::LogLevel::Info => LogLevel::Info,
        scryer_nab::LogLevel::Warn => LogLevel::Warn,
        scryer_nab::LogLevel::Error => LogLevel::Error,
    }
}

impl NabContext for PluginHost {
    async fn http(
        &self,
        request: scryer_nab::PluginHttpRequest,
    ) -> Result<scryer_nab::PluginHttpResponse, TransportError> {
        component::http(request).await.map_err(transport_error)
    }

    async fn sleep(&self, duration_ms: u64) {
        component::sleep(duration_ms).await;
    }

    fn monotonic_now_ms(&self) -> u64 {
        component::monotonic_now_ms()
    }

    fn operation_deadline_monotonic_ms(&self) -> u64 {
        component::operation_deadline_monotonic_ms()
    }

    fn wall_now_ms(&self) -> u64 {
        component::wall_now_ms()
    }

    fn config_get(&self, key: &str) -> Option<String> {
        component::config_get(key)
    }

    fn provider_profile(&self) -> Result<Option<&PluginNewznabProfile>, InvalidProviderProfile> {
        self.profile
            .get_or_init(|| {
                component::provider_profile()
                    .map(|profile| {
                        profile.map(
                            |scryer_plugin_sdk::PluginProviderProfile::Newznab(profile)| profile,
                        )
                    })
                    .map_err(|error| InvalidProviderProfile {
                        detail: error.to_string(),
                    })
            })
            .as_ref()
            .map(Option::as_ref)
            .map_err(Clone::clone)
    }

    fn state_get(&self, key: &str) -> Option<Vec<u8>> {
        component::state_get(key)
    }

    fn state_cas(&self, key: &str, expected: Option<&[u8]>, replacement: Option<&[u8]>) -> bool {
        component::state_cas(
            key,
            expected.map(<[u8]>::to_vec),
            replacement.map(<[u8]>::to_vec),
        )
    }

    fn log(&self, level: scryer_nab::LogLevel, message: &str) {
        scryer_plugin_pdk::log::log(log_level(level), message);
    }
}

/// The local hit budget refused the request. Carried beside the classified
/// error so [`is_hit_budget_exhausted_error`] can tell it apart by type.
#[derive(Debug)]
struct HitBudgetExhausted(String);

impl std::fmt::Display for HitBudgetExhausted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The engine's failure as the PDK error a plugin returns: classified once by
/// the engine, delivered unchanged by the PDK.
pub fn into_plugin_error(error: NabError) -> Error {
    if error.is_hit_budget_exhausted() {
        let marker = HitBudgetExhausted(error.to_string());
        return structured_plugin_error(error.into_plugin_error()).context(marker);
    }
    structured_plugin_error(error.into_plugin_error())
}

/// Whether `error` is the local hit budget refusing a request.
pub fn is_hit_budget_exhausted_error(error: &Error) -> bool {
    error.downcast_ref::<HitBudgetExhausted>().is_some()
}

/// Reads the descriptor-bound host configuration.
pub trait NewznabConfigFromHost: Sized {
    fn from_host() -> Result<Self, Error>;
}

impl NewznabConfigFromHost for NewznabConfig {
    fn from_host() -> Result<Self, Error> {
        NewznabConfig::from_context(&PluginHost::new()).map_err(into_plugin_error)
    }
}

/// Whether the host configuration asks for IMDb ids as `tt0123456`, for a
/// plugin that builds its own [`NewznabHttpBehavior`].
pub fn host_canonical_imdb_ids() -> bool {
    scryer_nab::canonical_imdb_ids_configured(&PluginHost::new())
}

/// Run one search on a built-in provider, as Scryer's native backend does.
pub async fn provider_search(
    provider: NabProvider,
    request: &SearchRequest,
) -> Result<SearchResponse, Error> {
    provider
        .search(&PluginHost::new(), request)
        .await
        .map_err(into_plugin_error)
}

/// Run one action on a built-in provider, as Scryer's native backend does.
pub async fn provider_action(
    provider: NabProvider,
    request: PluginActionRequest,
) -> Result<PluginActionResponse, Error> {
    provider
        .action(&PluginHost::new(), request)
        .await
        .map_err(into_plugin_error)
}

pub async fn execute_full_search(
    config: &NewznabConfig,
    req: &SearchRequest,
    extract_fn: MetadataExtractor,
) -> Result<SearchResponse, Error> {
    scryer_nab::execute_full_search(&PluginHost::new(), config, req, extract_fn)
        .await
        .map_err(into_plugin_error)
}

pub async fn execute_paged_search(
    config: &NewznabConfig,
    req: &SearchRequest,
    extract_fn: MetadataExtractor,
) -> Result<SearchResponse, Error> {
    scryer_nab::execute_paged_search(&PluginHost::new(), config, req, extract_fn)
        .await
        .map_err(into_plugin_error)
}

pub async fn execute_raw_search(
    config: &NewznabConfig,
    req: &SearchRequest,
    extract_fn: MetadataExtractor,
) -> Result<SearchResponse, Error> {
    scryer_nab::execute_raw_search(&PluginHost::new(), config, req, extract_fn)
        .await
        .map_err(into_plugin_error)
}

pub async fn polite_http_get(
    url: &str,
    accept: &str,
    behavior: &NewznabHttpBehavior,
) -> Result<(u16, String), Error> {
    scryer_nab::polite_http_get(&PluginHost::new(), url, accept, behavior)
        .await
        .map_err(into_plugin_error)
}

pub fn hit_budget_snapshot(
    behavior: &NewznabHttpBehavior,
) -> Result<Option<NewznabHitBudgetSnapshot>, Error> {
    scryer_nab::hit_budget_snapshot(&PluginHost::new(), behavior).map_err(into_plugin_error)
}

pub fn reserve_hit_budget_uses(
    behavior: &NewznabHttpBehavior,
    uses: u32,
) -> Result<Option<NewznabHitBudgetSnapshot>, Error> {
    scryer_nab::reserve_hit_budget_uses(&PluginHost::new(), behavior, uses)
        .map_err(into_plugin_error)
}

pub fn hit_budget_retry_after_seconds(
    behavior: &NewznabHttpBehavior,
    required_uses: u32,
) -> Result<Option<i64>, Error> {
    scryer_nab::hit_budget_retry_after_seconds(&PluginHost::new(), behavior, required_uses)
        .map_err(into_plugin_error)
}

pub async fn execute_provider_action(
    request: PluginActionRequest,
) -> Result<PluginActionResponse, Error> {
    scryer_nab::execute_provider_action(&PluginHost::new(), request)
        .await
        .map_err(into_plugin_error)
}

pub async fn newznab_connection_test(config: &NewznabConfig) -> Result<serde_json::Value, Error> {
    scryer_nab::newznab_connection_test(&PluginHost::new(), config)
        .await
        .map_err(into_plugin_error)
}

pub async fn newznab_categories_with_config(config: &NewznabConfig) -> serde_json::Value {
    scryer_nab::newznab_categories_with_config(&PluginHost::new(), config).await
}

#[cfg(test)]
mod tests;
