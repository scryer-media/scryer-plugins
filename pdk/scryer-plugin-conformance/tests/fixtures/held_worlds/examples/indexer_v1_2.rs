use held_worlds_fixture::descriptor;
use scryer_plugin_pdk::{Error, sdk};

fn describe() -> sdk::PluginDescriptor {
    descriptor(
        "held-indexer",
        sdk::ProviderDescriptor::Indexer(sdk::IndexerDescriptor {
            provider_type: "held-indexer".to_string(),
            provider_aliases: Vec::new(),
            config_fields: Vec::new(),
            provider_profiles: Vec::new(),
            search_semantics_version: None,
            strategy_plan: None,
            source_kind: sdk::IndexerSourceKind::default(),
            capabilities: sdk::IndexerCapabilities::default(),
            scoring_policies: Vec::new(),
            allowed_hosts: Vec::new(),
            rate_limit_seconds: None,
        }),
    )
}

async fn search(_request: sdk::PluginSearchRequest) -> Result<sdk::PluginSearchResponse, Error> {
    Ok(sdk::PluginSearchResponse::default())
}

scryer_plugin_pdk::__scryer_indexer_v1_2_component_main!(descriptor = describe, search = search);
