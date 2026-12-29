//! The descriptor and the rows both example indexers have.

use std::collections::HashMap;

use scryer_plugin_pdk::component::structured_plugin_error;
use scryer_plugin_pdk::sdk::*;
use scryer_plugin_pdk::{Error, plugin_error};

/// More rows than a host that stops early reads.
pub const MANY: usize = 1000;

pub fn descriptor(max_parallel_strategies: u32) -> PluginDescriptor {
    PluginDescriptor {
        id: "search-rows".into(),
        name: "search-rows".into(),
        version: "1.0.0".into(),
        sdk_version: SDK_VERSION.into(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Indexer(IndexerDescriptor {
            provider_type: "search-rows".into(),
            provider_aliases: vec![],
            config_fields: vec![],
            provider_profiles: vec![],
            search_semantics_version: None,
            strategy_plan: Some(IndexerStrategyPlanCapability {
                version: 1,
                max_parallel_strategies,
            }),
            source_kind: IndexerSourceKind::default(),
            capabilities: IndexerCapabilities::default(),
            scoring_policies: vec![],
            allowed_hosts: vec![],
            rate_limit_seconds: None,
        }),
    }
}

pub fn bare() -> PluginSearchResult {
    PluginSearchResult {
        title: "Example.Show.S01E03".into(),
        ..PluginSearchResult::default()
    }
}

pub fn every_field() -> PluginSearchResult {
    PluginSearchResult {
        title: "Example.Show.S01E02.1080p".into(),
        attributes: vec![
            PluginReleaseAttribute {
                origin: PluginReleaseAttributeOrigin::Attribute,
                namespace: Some("newznab".into()),
                namespace_uri: Some("http://www.example.com/attributes/".into()),
                name: "size".into(),
                value: "1".into(),
            },
            PluginReleaseAttribute {
                origin: PluginReleaseAttributeOrigin::Element,
                namespace: None,
                namespace_uri: None,
                name: "team".into(),
                value: "example".into(),
            },
        ],
        link: Some("https://indexer.example/link".into()),
        download_url: Some("https://indexer.example/download".into()),
        size_bytes: Some(2),
        published_at: Some("2026-01-02T03:04:05Z".into()),
        grabs: Some(3),
        languages: vec!["en".into(), "fr".into()],
        thumbs_up: Some(4),
        thumbs_down: Some(5),
        subtitles: vec!["de".into()],
        password_hint: Some("hint".into()),
        protected: Some(true),
        provider_extra: HashMap::from([
            (
                "nested".into(),
                serde_json::json!({ "list": [1, null, "a\"b"] }),
            ),
            ("plain".into(), serde_json::json!(1.5)),
        ]),
        guid: Some("guid".into()),
        info_url: Some("https://indexer.example/info".into()),
        source_kind: Some(IndexerSourceKind::Torrent),
        protocol: Some(IndexerProtocol::Http),
        external_ids: HashMap::from([
            ("tvdb_id".into(), "2".into()),
            ("imdb_id".into(), "tt0000001".into()),
        ]),
        categories: vec!["5040".into()],
        provider_categories: vec!["TV/HD".into()],
        magnet_url: Some("magnet:?xt=urn:btih:00".into()),
        info_hash_v1: Some("v1".into()),
        info_hash_v2: Some("v2".into()),
        seeders: Some(6),
        peers: Some(7),
        leechers: Some(8),
        download_volume_factor: Some(0.5),
        upload_volume_factor: Some(2.0),
        origin: Some("internal".into()),
        source: Some("web".into()),
        container: Some("mkv".into()),
        codec: Some("h264".into()),
        resolution: Some("1080p".into()),
        indexer_flags: vec!["freeleech".into()],
        comment_url: Some("https://indexer.example/comments".into()),
        minimum_seed_ratio: Some(1.5),
        minimum_seed_time_minutes: Some(9),
        season_pack_seed_ratio: Some(f64::NAN),
        season_pack_seed_time_minutes: Some(10),
        http: Some(PluginHttpRelease {
            provider: "example".into(),
            item_id: "item".into(),
            page_url: "https://video.example/item".into(),
            duration_seconds: Some(11),
            channel: Some(PluginHttpChannel {
                id: Some("channel".into()),
                name: "Example".into(),
            }),
            availability: HttpAvailability::GeoRestricted,
            rights_window: Some(PluginHttpRightsWindow {
                starts_at: Some("2026-01-01T00:00:00Z".into()),
                ends_at: Some("2026-02-01T00:00:00Z".into()),
            }),
            playlist: Some(PluginHttpPlaylistPosition {
                id: "list".into(),
                index: Some(12),
                count: Some(13),
            }),
            resources: vec![PluginHttpResource {
                transport: HttpTransport::Hls,
                role: HttpResourceRole::Muxed,
                url: "https://video.example/item.m3u8".into(),
                expires_at: Some("2026-01-01T01:00:00Z".into()),
                headers: vec![PluginHttpHeader {
                    name: "x-example".into(),
                    value: "1".into(),
                }],
                auth_ref: Some("token".into()),
                size_bytes: Some(14),
                size_estimate: Some(15),
                validators: PluginHttpValidators {
                    etag: Some("etag".into()),
                    last_modified: Some("yesterday".into()),
                    checksum: Some("sum".into()),
                },
                container: Some("mp4".into()),
                video: Some(PluginHttpVideoTrack {
                    codec: Some("av1".into()),
                    width: Some(16),
                    height: Some(17),
                    fps: Some(23.5),
                    bitrate: Some(18),
                }),
                audio: Some(PluginHttpAudioTrack {
                    codec: Some("opus".into()),
                    language: Some("en".into()),
                    role: Some(HttpAudioRole::AudioDescription),
                    channels: Some(19),
                    bitrate: Some(20),
                }),
                subtitle: Some(PluginHttpSubtitleTrack {
                    language: Some("fr".into()),
                    role: Some(HttpSubtitleRole::Forced),
                    format: Some("vtt".into()),
                }),
                separate_tracks: true,
                range_support: HttpRangeSupport::KnownNo,
            }],
            resolve: Some(PluginHttpResolve {
                action: "resolve".into(),
                ttl_seconds: Some(21),
            }),
        }),
    }
}

/// A row of the size a torrent indexer sends.
pub fn release(number: usize) -> PluginSearchResult {
    PluginSearchResult {
        title: format!("Example.Show.S01E{number:04}.Episode.Title.1080p.WEB-DL.H.264-EXAMPLE"),
        download_url: Some(format!(
            "https://indexer.example/download/{number}/example.torrent?key=0123456789abcdef"
        )),
        info_url: Some(format!("https://indexer.example/details/{number}")),
        guid: Some(format!("https://indexer.example/details/{number}")),
        published_at: Some("2026-01-02T03:04:05Z".into()),
        size_bytes: Some(1_610_612_736),
        info_hash_v1: Some(format!("{number:040x}")),
        seeders: Some(6),
        peers: Some(7),
        categories: vec!["TV".into(), "TV/HD".into()],
        provider_categories: vec!["5040".into()],
        external_ids: HashMap::from([
            ("tvdb_id".into(), "2".into()),
            ("imdb_id".into(), "tt0000001".into()),
        ]),
        attributes: (0..4)
            .map(|index| PluginReleaseAttribute {
                origin: PluginReleaseAttributeOrigin::Attribute,
                namespace: Some("torznab".into()),
                namespace_uri: Some("http://www.example.com/attributes/".into()),
                name: format!("attribute-{index}"),
                value: number.to_string(),
            })
            .collect(),
        ..PluginSearchResult::default()
    }
}

/// The error of a search that ended early, with the rows it has so far.
pub fn partial(response: PluginSearchResponse) -> Error {
    structured_plugin_error(PluginError {
        details: Some(PluginErrorDetails::IndexerSearch(
            IndexerSearchPluginError::PartialResults {
                response: Box::new(response),
                reason: IndexerSearchIncompleteReason::RateLimited,
                retry_after_seconds: Some(30),
            },
        )),
        ..plugin_error(PluginErrorCode::Temporary, "the search is incomplete").build()
    })
}

pub fn no_answer() -> Error {
    structured_plugin_error(
        plugin_error(PluginErrorCode::Unsupported, "this query has no answer").build(),
    )
}
