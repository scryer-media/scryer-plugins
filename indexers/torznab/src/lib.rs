use std::collections::HashMap;

use newznab_common::{
    Capabilities, IndexerCategoryModel, IndexerCategoryValueKind, IndexerDescriptor,
    IndexerFeedMode, IndexerLimitCapabilities, IndexerProtocol, IndexerResponseFeatures,
    IndexerSearchInput, IndexerSourceKind, IndexerTorrentCapabilities, NabProvider,
    PluginActionRequest, PluginActionResponse, PluginDescriptor, ProviderDescriptor, SDK_VERSION,
    SearchRequest, SearchResponse, current_sdk_constraint, provider_action, provider_search,
    standard_config_fields,
};
use scryer_plugin_pdk::*;

fn build_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: "torznab".to_string(),
        name: "Torznab Indexer".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: Vec::new(),
        provider: ProviderDescriptor::Indexer(IndexerDescriptor {
            provider_type: "torznab".to_string(),
            provider_aliases: vec!["jackett".to_string()],
            provider_profiles: vec![],
            search_semantics_version: Some(3),
            strategy_plan: Some(scryer_plugin_sdk::IndexerStrategyPlanCapability {
                version: 1,
                max_parallel_strategies: 4,
            }),
            source_kind: IndexerSourceKind::Torrent,
            capabilities: Capabilities {
                raw_nab_search: true,
                resolve_network_endpoints: false,
                http: None,
                dynamic_config_fields: None,
                supported_ids: HashMap::from([
                    ("movie".into(), vec!["imdb_id".into()]),
                    ("series".into(), vec!["tvdb_id".into()]),
                    ("anime".into(), vec!["tvdb_id".into()]),
                ]),
                deduplicates_aliases: false,
                season_param: Some("season".into()),
                episode_param: Some("ep".into()),
                query_param: Some("q".into()),
                supported_query_facets: vec![],
                search: true,
                imdb_search: true,
                tvdb_search: true,
                anidb_search: false,
                rss: true,
                protocols: vec![IndexerProtocol::Torrent],
                feed_modes: vec![
                    IndexerFeedMode::Recent,
                    IndexerFeedMode::Rss,
                    IndexerFeedMode::AutomaticSearch,
                    IndexerFeedMode::InteractiveSearch,
                ],
                search_inputs: vec![
                    IndexerSearchInput::TitleQuery,
                    IndexerSearchInput::IdQuery,
                    IndexerSearchInput::AggregateIdQuery,
                    IndexerSearchInput::Season,
                    IndexerSearchInput::Episode,
                    IndexerSearchInput::AbsoluteEpisode,
                    IndexerSearchInput::Category,
                    IndexerSearchInput::Limit,
                ],
                supported_external_ids: vec![
                    "imdb_id".into(),
                    "tvdb_id".into(),
                    "tmdb_id".into(),
                    "tvmaze_id".into(),
                    "tvrage_id".into(),
                    "anidb_id".into(),
                ],
                category_model: Some(IndexerCategoryModel {
                    value_kinds: vec![IndexerCategoryValueKind::Numeric],
                    separate_anime_categories: true,
                    provider_category_metadata: true,
                    ..IndexerCategoryModel::default()
                }),
                limits: Some(IndexerLimitCapabilities {
                    page_size: Some(100),
                    max_page_size: Some(100),
                    max_pages: Some(30),
                    rate_limit_hint_seconds: Some(2),
                    api_quota_supported: true,
                    grab_quota_supported: true,
                    // Paged responses carry at most one provider page, so a host
                    // must follow `next_cursor` to see the rest. Hosts that cannot
                    // are kept off this release by the SDK floor above (3.14).
                    paged_search: true,
                }),
                torrent: Some(IndexerTorrentCapabilities {
                    reports_seeders: true,
                    reports_peers: true,
                    reports_leechers: true,
                    reports_info_hash: true,
                    reports_magnet_uri: true,
                    reports_volume_factors: true,
                    supports_private_tracker_flags: true,
                    supports_seed_requirements: true,
                }),
                response_features: Some(IndexerResponseFeatures {
                    languages: true,
                    subtitles: true,
                    grabs: true,
                    votes: true,
                    comments: true,
                    info_url: true,
                    guid: true,
                    raw_provider_metadata: true,
                    password_hint: true,
                    protection_hint: true,
                }),
                ..Capabilities::default()
            },
            scoring_policies: vec![],
            config_fields: standard_config_fields(None),
            allowed_hosts: vec![],
            rate_limit_seconds: Some(2),
        }),
    }
}

async fn search(req: SearchRequest) -> Result<SearchResponse, Error> {
    provider_search(NabProvider::Torznab, &req).await
}

async fn action(request: PluginActionRequest) -> Result<PluginActionResponse, Error> {
    provider_action(NabProvider::Torznab, request).await
}

scryer_plugin_pdk::scryer_indexer_v1_2_component_main!(
    descriptor = build_descriptor,
    search = search,
    action = action,
);

#[cfg(test)]
mod wire_tests;

#[cfg(test)]
mod tests {
    use newznab_common::test_host;

    use super::*;

    #[test]
    fn descriptor_is_torznab() {
        let json = serde_json::to_string(&build_descriptor()).unwrap();
        assert!(json.contains("torznab"));
    }

    #[test]
    fn a_rejected_api_key_reaches_the_host_as_invalid_api_key() {
        test_host::answer(
            &[
                ("base_url", "https://torznab.example.invalid"),
                ("api_key", "synthetic-key"),
            ],
            200,
            r#"<?xml version="1.0" encoding="UTF-8"?><error code="100" description="Invalid API Key"/>"#,
        );
        let request = SearchRequest {
            query: "Synthetic Title".to_string(),
            ..SearchRequest::default()
        };

        let error = test_host::run(search(request)).expect_err("the key is rejected");
        let error = scryer_plugin_pdk::error::plugin_error_from(&error);
        assert_eq!(error.code, PluginErrorCode::from(codes::INVALID_API_KEY));
        assert!(!error.public_message.contains("Invalid API Key"));
    }
}
