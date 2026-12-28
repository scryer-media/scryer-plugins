//! A host for indexer components of contract 1.3, whose search rows are a
//! stream of typed records.
//!
//! It holds a component to the order the contract sets: at most one stream per
//! reply or event, closed before the reply or event it belongs to, and no rows
//! left in the JSON. A breach ends the invocation with a [`RowsRefusal`], which
//! `downcast_ref` finds in the error.

use std::fmt;
use std::num::NonZeroUsize;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use scryer_plugin_sdk::host::{
    PluginConfigGetRequest, PluginHostRequest, PluginHostResponse,
    PluginHttpRequest as SdkPluginHttpRequest,
};
use scryer_plugin_sdk::{
    IndexerSearchPluginError, PluginErrorDetails, PluginResult, PluginSearchPlanRequest,
    PluginSearchPlanSummary, PluginSearchRequest, PluginSearchResponse, PluginSearchStrategyEvent,
};
use wasmtime::component::{
    Access, Accessor, HasSelf, Linker, Source, StreamConsumer, StreamReader, StreamResult,
};
use wasmtime::{Engine, Store, StoreContextMut};
use wasmtime_wasi::runtime::in_tokio;

use crate::component::{engine, load};
use crate::held;
use crate::{Ctx, HostResponder};

mod indexer_world {
    wasmtime::component::bindgen!({
        world: "scryer:indexer/indexer-plugin@1.3.0",
        path: [
            "../scryer-plugin-pdk/wit/payload-v1.0.0",
            "../scryer-plugin-pdk/wit/indexer-v1.1.0",
            "../scryer-plugin-pdk/wit/indexer-v1.3.0",
        ],
        with: {
            "scryer:payload/held@1.0.0": crate::held::held,
        },
        imports: {
            "scryer:indexer/results.accept-rows": store | trappable,
            "scryer:indexer/host.emit-strategy-event": async | store | trappable,
            default: async,
        },
        exports: { default: async },
        additional_derives: [PartialEq],
    });
}

pub use indexer_world::scryer::indexer1_3_0::results;
pub use indexer_world::{IndexerPlugin, InvocationError};

use indexer_world::scryer::indexer1_1_0::host;
use results::SearchRow;

// ---------------------------------------------------------------------------
// What a search delivered
// ---------------------------------------------------------------------------

/// How a component broke the contract of `accept-rows`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowsRefusal {
    /// A second stream for one reply or event.
    SecondStream,
    /// The stream was still open when the reply or event arrived.
    StreamOpen,
    /// The reply or event carries rows in its JSON.
    RowsInJson,
    /// The stream names another strategy than the event that followed, or one
    /// in a `search`, or none in a `search-plan`.
    WrongStrategy,
    /// The invocation ended with rows no reply or event claimed.
    Unclaimed,
}

impl fmt::Display for RowsRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SecondStream => "a second stream of rows for one reply or event",
            Self::StreamOpen => "a reply or event before its stream of rows was closed",
            Self::RowsInJson => "a reply or event with rows in its JSON",
            Self::WrongStrategy => "a stream of rows for another strategy",
            Self::Unclaimed => "a stream of rows without a reply or event",
        })
    }
}

impl std::error::Error for RowsRefusal {}

/// One thing the component sent.
#[derive(Clone, Debug)]
pub enum Delivery {
    Row {
        strategy: Option<String>,
        row: Box<SearchRow>,
    },
    Event(PluginSearchStrategyEvent),
}

/// The stream the component handed over for its next reply or event.
struct Accepted {
    strategy: Option<String>,
    open: Arc<AtomicBool>,
}

/// What the running or last invocation sent, in order.
#[derive(Default)]
pub struct SearchDelivery {
    pub delivered: Vec<Delivery>,
    /// The host stops listening to a stream after this many of its rows.
    pub stop_after: Option<NonZeroUsize>,
    /// How many streams of rows the component handed over.
    pub streams: usize,
    accepted: Option<Accepted>,
}

impl SearchDelivery {
    /// The rows of one strategy, or of a `search`.
    pub fn rows(&self, of: Option<&str>) -> Vec<&SearchRow> {
        self.delivered
            .iter()
            .filter_map(|delivery| match delivery {
                Delivery::Row { strategy, row } if strategy.as_deref() == of => Some(&**row),
                Delivery::Row { .. } | Delivery::Event(_) => None,
            })
            .collect()
    }

    fn begin(&mut self) {
        self.delivered.clear();
        self.streams = 0;
        self.accepted = None;
    }

    /// Checks a reply or event against the stream that came before it.
    fn claim(
        &mut self,
        strategy: Option<&str>,
        result: &PluginResult<PluginSearchResponse>,
    ) -> Result<(), RowsRefusal> {
        if !rows_in_json(result).is_empty() {
            return Err(RowsRefusal::RowsInJson);
        }
        let Some(accepted) = self.accepted.take() else {
            return Ok(());
        };
        if accepted.open.load(Ordering::Relaxed) {
            return Err(RowsRefusal::StreamOpen);
        }
        if accepted.strategy.as_deref() != strategy {
            return Err(RowsRefusal::WrongStrategy);
        }
        Ok(())
    }
}

fn rows_in_json(
    result: &PluginResult<PluginSearchResponse>,
) -> &[scryer_plugin_sdk::PluginSearchResult] {
    match result {
        PluginResult::Ok(response) => &response.results,
        PluginResult::Err(error) => match &error.details {
            Some(PluginErrorDetails::IndexerSearch(IndexerSearchPluginError::PartialResults {
                response,
                ..
            })) => &response.results,
            Some(PluginErrorDetails::IndexerSearch(
                IndexerSearchPluginError::Deferred { .. }
                | IndexerSearchPluginError::InvalidResponse { .. },
            ))
            | None => &[],
        },
    }
}

/// Reads one row per poll, so a component is never more than a row ahead.
struct RowReader {
    strategy: Option<String>,
    taken: usize,
    open: Arc<AtomicBool>,
}

/// Wasmtime drops the consumer when either end of the stream closes.
impl Drop for RowReader {
    fn drop(&mut self) {
        self.open.store(false, Ordering::Relaxed);
    }
}

impl<R: HostResponder> StreamConsumer<Ctx<R>> for RowReader {
    type Item = SearchRow;

    fn poll_consume(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        mut store: StoreContextMut<'_, Ctx<R>>,
        mut source: Source<'_, SearchRow>,
        _finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let mut row = None;
        source.read(&mut store, &mut row)?;
        let Some(row) = row else {
            return Poll::Ready(Ok(StreamResult::Completed));
        };
        let reader = self.get_mut();
        reader.taken += 1;
        let search = &mut store.data_mut().search;
        search.delivered.push(Delivery::Row {
            strategy: reader.strategy.clone(),
            row: Box::new(row),
        });
        let enough = search
            .stop_after
            .is_some_and(|limit| reader.taken >= limit.get());
        Poll::Ready(Ok(if enough {
            StreamResult::Dropped
        } else {
            StreamResult::Completed
        }))
    }
}

// ---------------------------------------------------------------------------
// The imports of the world
// ---------------------------------------------------------------------------

impl<R: HostResponder> results::Host for Ctx<R> {}

impl<R: HostResponder> results::HostWithStore<Ctx<R>> for HasSelf<Ctx<R>> {
    fn accept_rows(
        mut store: Access<'_, Ctx<R>, Self>,
        strategy: Option<String>,
        rows: StreamReader<SearchRow>,
    ) -> wasmtime::Result<()> {
        let search = &mut store.get().search;
        if search.accepted.is_some() {
            return Err(RowsRefusal::SecondStream.into());
        }
        search.streams += 1;
        let open = Arc::new(AtomicBool::new(true));
        search.accepted = Some(Accepted {
            strategy: strategy.clone(),
            open: Arc::clone(&open),
        });
        rows.pipe(
            &mut store,
            RowReader {
                strategy,
                taken: 0,
                open,
            },
        )
    }
}

impl<R: HostResponder> host::Host for Ctx<R> {
    async fn monotonic_now_ms(&mut self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Finite, so that a component that waits for its turn still ends.
    async fn operation_deadline_monotonic_ms(&mut self) -> u64 {
        self.monotonic_now_ms().await.saturating_add(30_000)
    }

    async fn wall_now_ms(&mut self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |now| u64::try_from(now.as_millis()).unwrap_or(u64::MAX))
    }

    async fn config_get(&mut self, key: String) -> Option<String> {
        match self.dispatch(PluginHostRequest::ConfigGet(PluginConfigGetRequest { key })) {
            Ok(PluginHostResponse::ConfigGet(PluginResult::Ok(response))) => response.value,
            _ => None,
        }
    }

    async fn provider_profile(&mut self) -> Option<Vec<u8>> {
        None
    }

    async fn state_get(&mut self, key: String) -> Option<Vec<u8>> {
        self.script.runtime_state.get(&key).cloned()
    }

    async fn state_cas(
        &mut self,
        key: String,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
    ) -> bool {
        if self.script.runtime_state.get(&key) != expected.as_ref() {
            return false;
        }
        match replacement {
            Some(value) => self.script.runtime_state.insert(key, value),
            None => self.script.runtime_state.remove(&key),
        };
        true
    }

    async fn log(&mut self, level: host::LogLevel, message: String) {
        eprintln!("[guest {level:?}] {message}");
    }
}

impl<R: HostResponder> host::HostWithStore<Ctx<R>> for HasSelf<Ctx<R>> {
    async fn http(
        accessor: &Accessor<Ctx<R>, Self>,
        request: host::HttpRequest,
    ) -> Result<host::HttpResponse, host::TransportError> {
        let request = PluginHostRequest::Http(SdkPluginHttpRequest {
            url: request.url,
            method: Some(request.method),
            headers: request
                .headers
                .into_iter()
                .map(|header| (header.name, header.value))
                .collect(),
            body: request.body,
        });
        match accessor.with(|mut access| access.get().dispatch(request)) {
            Ok(PluginHostResponse::Http(PluginResult::Ok(response))) => Ok(host::HttpResponse {
                status: response.status,
                headers: response
                    .headers
                    .into_iter()
                    .map(|(name, value)| host::Header { name, value })
                    .collect(),
                body: response.body,
            }),
            Ok(PluginHostResponse::Http(PluginResult::Err(_))) => {
                Err(host::TransportError::ForbiddenOrigin)
            }
            Ok(_) | Err(_) => Err(host::TransportError::Transport),
        }
    }

    /// Real time, capped so that a component cannot park the suite.
    async fn sleep(_accessor: &Accessor<Ctx<R>, Self>, duration_ms: u64) {
        tokio::time::sleep(Duration::from_millis(duration_ms.min(50))).await;
    }

    async fn emit_strategy_event(
        accessor: &Accessor<Ctx<R>, Self>,
        event: Vec<u8>,
    ) -> wasmtime::Result<Result<(), host::StrategyEventError>> {
        let event: PluginSearchStrategyEvent = serde_json::from_slice(&event)?;
        accessor.with(|mut access| {
            let search = &mut access.get().search;
            search.claim(Some(&event.strategy_id), &event.result)?;
            search.delivered.push(Delivery::Event(event));
            Ok(Ok(()))
        })
    }
}

// ---------------------------------------------------------------------------
// Driving a component
// ---------------------------------------------------------------------------

fn linker<R: HostResponder>(engine: &Engine) -> Linker<Ctx<R>> {
    let mut linker = Linker::new(engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker).expect("register WASI Preview 2");
    host::add_to_linker::<Ctx<R>, HasSelf<Ctx<R>>>(&mut linker, |ctx| ctx)
        .expect("register the indexer host");
    results::add_to_linker::<Ctx<R>, HasSelf<Ctx<R>>>(&mut linker, |ctx| ctx)
        .expect("register the search rows");
    held::add_to_linker(&mut linker);
    linker
}

/// Loads a component of contract 1.3 into a store of its own.
pub fn instantiate<R: HostResponder>(
    wasm_path: &Path,
    ctx: Ctx<R>,
) -> (Store<Ctx<R>>, IndexerPlugin) {
    let engine = engine();
    let component = load(&engine, wasm_path);
    let linker = linker::<R>(&engine);
    let mut store = Store::new(&engine, ctx);
    store.limiter(|ctx| &mut ctx.memory);
    let plugin = in_tokio(IndexerPlugin::instantiate_async(
        &mut store, &component, &linker,
    ))
    .expect("instantiate the indexer component");
    (store, plugin)
}

/// The bytes of the component's descriptor.
pub fn describe<R: HostResponder>(
    store: &mut Store<Ctx<R>>,
    plugin: &IndexerPlugin,
) -> wasmtime::Result<Vec<u8>> {
    in_tokio(plugin.call_describe(&mut *store))
}

/// Runs `search`. The rows are in the context's [`SearchDelivery`]. The outer
/// error is a trap, a [`RowsRefusal`] or a reply that is not JSON.
pub fn search<R: HostResponder>(
    store: &mut Store<Ctx<R>>,
    plugin: &IndexerPlugin,
    request: &PluginSearchRequest,
) -> wasmtime::Result<Result<PluginResult<PluginSearchResponse>, InvocationError>> {
    store.data_mut().search.begin();
    let request = serde_json::to_vec(request)?;
    let answer = in_tokio(async {
        store
            .run_concurrent(async |accessor| plugin.call_search(accessor, request).await)
            .await?
    })?;
    let reply = match answer {
        Ok(encoded) => serde_json::from_slice(&encoded)?,
        Err(error) => return Ok(Err(error)),
    };
    store.data_mut().search.claim(None, &reply)?;
    Ok(Ok(reply))
}

/// Runs `search-plan`. The rows and events are in the context's
/// [`SearchDelivery`]. The outer error is a trap, a [`RowsRefusal`] or a reply
/// that is not JSON.
pub fn search_plan<R: HostResponder>(
    store: &mut Store<Ctx<R>>,
    plugin: &IndexerPlugin,
    plan: &PluginSearchPlanRequest,
) -> wasmtime::Result<Result<PluginSearchPlanSummary, InvocationError>> {
    store.data_mut().search.begin();
    let request = serde_json::to_vec(plan)?;
    let answer = in_tokio(async {
        store
            .run_concurrent(async |accessor| plugin.call_search_plan(accessor, request).await)
            .await?
    })?;
    let summary = match answer {
        Ok(encoded) => serde_json::from_slice(&encoded)?,
        Err(error) => return Ok(Err(error)),
    };
    if store.data().search.accepted.is_some() {
        return Err(RowsRefusal::Unclaimed.into());
    }
    Ok(Ok(summary))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::OnceLock;

    use scryer_plugin_sdk::PluginSearchStrategyRequest;

    use super::results::*;
    use super::*;
    use crate::{DefaultResponder, Script, WasiTarget, assert_describe_was_pure, descriptor_from};

    /// The folder of the example indexers, built the way a plugin is.
    fn built() -> &'static Path {
        static BUILT: OnceLock<PathBuf> = OnceLock::new();
        BUILT.get_or_init(|| {
            let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/search_rows");
            let target = fixture.join("target");
            let wasi = WasiTarget::Wasip2.as_str();
            let status = Command::new(env!("CARGO"))
                .args(["build", "--locked", "--release", "--lib", "--examples"])
                .args(["--target", wasi, "--manifest-path"])
                .arg(fixture.join("Cargo.toml"))
                .arg("--target-dir")
                .arg(&target)
                .status()
                .expect("cargo runs");
            assert!(status.success(), "the example indexers do not build");
            target.join(wasi).join("release")
        })
    }

    fn loaded_from(artifact: &str) -> (Store<Ctx>, IndexerPlugin) {
        instantiate(
            &built().join(artifact),
            Ctx::new(Script::default(), DefaultResponder),
        )
    }

    /// The example whose handler returns its rows.
    fn loaded() -> (Store<Ctx>, IndexerPlugin) {
        loaded_from("search_rows_fixture.wasm")
    }

    /// The example whose handler pushes them.
    fn loaded_sink() -> (Store<Ctx>, IndexerPlugin) {
        loaded_from("examples/search_row_sink.wasm")
    }

    /// The example answers by the query it is given.
    fn request(query: &str) -> PluginSearchRequest {
        serde_json::from_value(serde_json::json!({ "query": query })).unwrap()
    }

    fn titles<'a>(rows: &[&'a SearchRow]) -> Vec<&'a str> {
        rows.iter().map(|row| row.title.as_str()).collect()
    }

    fn text(value: &str) -> Option<String> {
        Some(value.to_string())
    }

    fn sorted<T: Clone>(items: &[T], key: impl Fn(&T) -> &str) -> Vec<T> {
        let mut items = items.to_vec();
        items.sort_by(|left, right| key(left).cmp(key(right)));
        items
    }

    /// A title and nothing else.
    fn bare(title: &str) -> SearchRow {
        SearchRow {
            title: title.to_string(),
            attributes: vec![],
            link: None,
            download_url: None,
            size_bytes: None,
            published_at: None,
            grabs: None,
            languages: vec![],
            thumbs_up: None,
            thumbs_down: None,
            subtitles: vec![],
            password_hint: None,
            protected: None,
            provider_extra: vec![],
            guid: None,
            info_url: None,
            source_kind: None,
            protocol: None,
            external_ids: vec![],
            categories: vec![],
            provider_categories: vec![],
            magnet_url: None,
            info_hash_v1: None,
            info_hash_v2: None,
            seeders: None,
            peers: None,
            leechers: None,
            download_volume_factor: None,
            upload_volume_factor: None,
            origin: None,
            source: None,
            container: None,
            codec: None,
            resolution: None,
            indexer_flags: vec![],
            comment_url: None,
            minimum_seed_ratio: None,
            minimum_seed_time_minutes: None,
            season_pack_seed_ratio: None,
            season_pack_seed_time_minutes: None,
            http: None,
        }
    }

    /// What the example's `every-field` row holds, with the maps in key order.
    fn every_field() -> SearchRow {
        SearchRow {
            title: "Example.Show.S01E02.1080p".to_string(),
            attributes: vec![
                ReleaseAttribute {
                    origin: AttributeOrigin::Attribute,
                    namespace: text("newznab"),
                    namespace_uri: text("http://www.example.com/attributes/"),
                    name: "size".to_string(),
                    value: "1".to_string(),
                },
                ReleaseAttribute {
                    origin: AttributeOrigin::Element,
                    namespace: None,
                    namespace_uri: None,
                    name: "team".to_string(),
                    value: "example".to_string(),
                },
            ],
            link: text("https://indexer.example/link"),
            download_url: text("https://indexer.example/download"),
            size_bytes: Some(2),
            published_at: text("2026-01-02T03:04:05Z"),
            grabs: Some(3),
            languages: vec!["en".to_string(), "fr".to_string()],
            thumbs_up: Some(4),
            thumbs_down: Some(5),
            subtitles: vec!["de".to_string()],
            password_hint: text("hint"),
            protected: Some(true),
            provider_extra: vec![
                ExtraValue {
                    key: "nested".to_string(),
                    json: r#"{"list":[1,null,"a\"b"]}"#.to_string(),
                },
                ExtraValue {
                    key: "plain".to_string(),
                    json: "1.5".to_string(),
                },
            ],
            guid: text("guid"),
            info_url: text("https://indexer.example/info"),
            source_kind: Some(SourceKind::Torrent),
            protocol: Some(Protocol::Http),
            external_ids: vec![
                ExternalId {
                    key: "imdb_id".to_string(),
                    value: "tt0000001".to_string(),
                },
                ExternalId {
                    key: "tvdb_id".to_string(),
                    value: "2".to_string(),
                },
            ],
            categories: vec!["5040".to_string()],
            provider_categories: vec!["TV/HD".to_string()],
            magnet_url: text("magnet:?xt=urn:btih:00"),
            info_hash_v1: text("v1"),
            info_hash_v2: text("v2"),
            seeders: Some(6),
            peers: Some(7),
            leechers: Some(8),
            download_volume_factor: Some(0.5),
            upload_volume_factor: Some(2.0),
            origin: text("internal"),
            source: text("web"),
            container: text("mkv"),
            codec: text("h264"),
            resolution: text("1080p"),
            indexer_flags: vec!["freeleech".to_string()],
            comment_url: text("https://indexer.example/comments"),
            minimum_seed_ratio: Some(1.5),
            minimum_seed_time_minutes: Some(9),
            // Not a number in the example.
            season_pack_seed_ratio: None,
            season_pack_seed_time_minutes: Some(10),
            http: Some(HttpRelease {
                provider: "example".to_string(),
                item_id: "item".to_string(),
                page_url: "https://video.example/item".to_string(),
                duration_seconds: Some(11),
                channel: Some(HttpChannel {
                    id: text("channel"),
                    name: "Example".to_string(),
                }),
                availability: HttpAvailability::GeoRestricted,
                rights_window: Some(HttpRightsWindow {
                    starts_at: text("2026-01-01T00:00:00Z"),
                    ends_at: text("2026-02-01T00:00:00Z"),
                }),
                playlist: Some(HttpPlaylistPosition {
                    id: "list".to_string(),
                    index: Some(12),
                    count: Some(13),
                }),
                resources: vec![HttpResource {
                    transport: HttpTransport::Hls,
                    role: HttpResourceRole::Muxed,
                    url: "https://video.example/item.m3u8".to_string(),
                    expires_at: text("2026-01-01T01:00:00Z"),
                    headers: vec![HttpHeader {
                        name: "x-example".to_string(),
                        value: "1".to_string(),
                    }],
                    auth_ref: text("token"),
                    size_bytes: Some(14),
                    size_estimate: Some(15),
                    validators: HttpValidators {
                        etag: text("etag"),
                        last_modified: text("yesterday"),
                        checksum: text("sum"),
                    },
                    container: text("mp4"),
                    video: Some(HttpVideoTrack {
                        codec: text("av1"),
                        width: Some(16),
                        height: Some(17),
                        fps: Some(23.5),
                        bitrate: Some(18),
                    }),
                    audio: Some(HttpAudioTrack {
                        codec: text("opus"),
                        language: text("en"),
                        role: Some(HttpAudioRole::AudioDescription),
                        channels: Some(19),
                        bitrate: Some(20),
                    }),
                    subtitle: Some(HttpSubtitleTrack {
                        language: text("fr"),
                        role: Some(HttpSubtitleRole::Forced),
                        format: text("vtt"),
                    }),
                    separate_tracks: true,
                    range_support: HttpRangeSupport::KnownNo,
                }],
                resolve: Some(HttpResolve {
                    action: "resolve".to_string(),
                    ttl_seconds: Some(21),
                }),
            }),
        }
    }

    #[test]
    fn the_example_describes_itself_without_the_host() {
        let (mut store, plugin) = loaded();
        let descriptor = descriptor_from(&describe(&mut store, &plugin).unwrap());
        assert_eq!(descriptor["id"], "search-rows");
        assert_describe_was_pure(&store.data().script);
    }

    #[test]
    fn a_row_keeps_every_field() {
        every_field_arrives(loaded());
    }

    #[test]
    fn a_pushed_row_keeps_every_field() {
        every_field_arrives(loaded_sink());
    }

    fn every_field_arrives((mut store, plugin): (Store<Ctx>, IndexerPlugin)) {
        let reply = search(&mut store, &plugin, &request("every-field"))
            .unwrap()
            .unwrap();
        let PluginResult::Ok(reply) = reply else {
            panic!("the search failed: {reply:?}");
        };
        assert_eq!(reply.next_cursor.as_deref(), Some("next"));
        assert_eq!(reply.api_current, Some(1));

        let rows = store.data().search.rows(None);
        assert_eq!(rows.len(), 2);
        let mut full = rows[0].clone();
        full.provider_extra = sorted(&full.provider_extra, |extra| &extra.key);
        full.external_ids = sorted(&full.external_ids, |id| &id.key);
        assert_eq!(full, every_field());
        assert_eq!(*rows[1], bare("Example.Show.S01E03"));
    }

    #[test]
    fn partial_rows_come_before_the_error() {
        partial_rows_arrive(loaded());
    }

    #[test]
    fn rows_pushed_before_an_error_are_its_partial_rows() {
        partial_rows_arrive(loaded_sink());
    }

    fn partial_rows_arrive((mut store, plugin): (Store<Ctx>, IndexerPlugin)) {
        let reply = search(&mut store, &plugin, &request("partial"))
            .unwrap()
            .unwrap();
        let PluginResult::Err(error) = reply else {
            panic!("the search did not fail: {reply:?}");
        };
        assert!(matches!(
            error.details,
            Some(PluginErrorDetails::IndexerSearch(
                IndexerSearchPluginError::PartialResults { .. }
            ))
        ));
        assert_eq!(
            store.data().search.rows(None),
            [&bare("Example.Show.S01E03")]
        );
    }

    #[test]
    fn each_strategy_delivers_its_rows_before_its_event() {
        let (mut store, plugin) = loaded();
        let strategy = |id: &str, query: &str| PluginSearchStrategyRequest {
            strategy_id: id.to_string(),
            labels: vec![],
            request: request(query),
        };
        let plan = PluginSearchPlanRequest {
            plan_id: "plan".to_string(),
            strategies: vec![
                strategy("full", "every-field"),
                strategy("empty", "nothing"),
                strategy("partial", "partial"),
            ],
        };
        let summary = search_plan(&mut store, &plugin, &plan).unwrap().unwrap();
        assert_eq!(summary.emitted_strategy_ids, ["full", "empty", "partial"]);

        let order: Vec<(&str, &str)> = store
            .data()
            .search
            .delivered
            .iter()
            .map(|delivery| match delivery {
                Delivery::Row { strategy, row } => {
                    (strategy.as_deref().unwrap_or("none"), row.title.as_str())
                }
                Delivery::Event(event) => (event.strategy_id.as_str(), "event"),
            })
            .collect();
        assert_eq!(
            order,
            [
                ("full", "Example.Show.S01E02.1080p"),
                ("full", "Example.Show.S01E03"),
                ("full", "event"),
                ("empty", "event"),
                ("partial", "Example.Show.S01E03"),
                ("partial", "event"),
            ]
        );
    }

    #[test]
    fn a_component_stops_when_the_host_stops_reading() {
        let (mut store, plugin) = loaded();
        store.data_mut().search.stop_after = NonZeroUsize::new(3);
        let answer = search(&mut store, &plugin, &request("many")).unwrap();
        assert!(matches!(answer, Err(InvocationError::Cancelled)));
        assert_eq!(store.data().search.rows(None).len(), 3);
    }

    #[test]
    fn a_plan_stops_when_the_host_stops_reading() {
        let (mut store, plugin) = loaded();
        store.data_mut().search.stop_after = NonZeroUsize::new(3);
        let plan = PluginSearchPlanRequest {
            plan_id: "plan".to_string(),
            strategies: ["first", "second"]
                .map(|id| PluginSearchStrategyRequest {
                    strategy_id: id.to_string(),
                    labels: vec![],
                    request: request("many"),
                })
                .into(),
        };
        let answer = search_plan(&mut store, &plugin, &plan).unwrap();
        assert!(matches!(answer, Err(InvocationError::Cancelled)));
        let delivered = &store.data().search.delivered;
        assert_eq!(delivered.len(), 3);
        assert_eq!(store.data().search.rows(Some("first")).len(), 3);
    }

    #[test]
    fn a_second_stream_for_one_reply_is_refused() {
        let (mut store, plugin) = loaded();
        let error = search(&mut store, &plugin, &request("second-stream")).unwrap_err();
        assert_eq!(
            error.downcast_ref::<RowsRefusal>(),
            Some(&RowsRefusal::SecondStream),
            "{error:?}"
        );
    }

    #[test]
    fn a_handler_that_pushes_nothing_opens_no_stream() {
        let (mut store, plugin) = loaded_sink();
        let reply = search(&mut store, &plugin, &request("nothing"))
            .unwrap()
            .unwrap();
        assert!(matches!(reply, PluginResult::Ok(_)));
        assert!(store.data().search.delivered.is_empty());
        assert_eq!(store.data().search.streams, 0);
    }

    #[test]
    fn rows_a_handler_returns_follow_the_ones_it_pushed() {
        let (mut store, plugin) = loaded_sink();
        let reply = search(&mut store, &plugin, &request("pushed-and-returned"))
            .unwrap()
            .unwrap();
        assert!(matches!(reply, PluginResult::Ok(_)));
        let search = &store.data().search;
        assert_eq!(
            titles(&search.rows(None)),
            ["Example.Show.S01E02.1080p", "Example.Show.S01E03"]
        );
        assert_eq!(search.streams, 1);
    }

    #[test]
    fn a_pushing_handler_ends_when_the_host_stops_reading() {
        // The second one ignores what `push` tells it.
        for query in ["many", "many-regardless"] {
            let (mut store, plugin) = loaded_sink();
            store.data_mut().search.stop_after = NonZeroUsize::new(3);
            let answer = search(&mut store, &plugin, &request(query)).unwrap();
            assert!(matches!(answer, Err(InvocationError::Cancelled)), "{query}");
            assert_eq!(store.data().search.rows(None).len(), 3, "{query}");
        }
    }

    /// Four strategies run at once and give way to each other between their
    /// rows. The harness refuses a second open stream and an event that is not
    /// the open stream's own.
    #[test]
    fn strategies_that_run_together_send_their_rows_one_after_another() {
        let (mut store, plugin) = loaded_sink();
        let ids = ["first", "second", "empty", "third", "fourth"];
        let plan = PluginSearchPlanRequest {
            plan_id: "plan".to_string(),
            strategies: ids
                .map(|id| PluginSearchStrategyRequest {
                    strategy_id: id.to_string(),
                    labels: vec![],
                    request: request(if id == "empty" { "nothing" } else { "paged" }),
                })
                .into(),
        };
        let summary = search_plan(&mut store, &plugin, &plan).unwrap().unwrap();

        // Row after row, then the event, whichever strategy comes first.
        let search = &store.data().search;
        let mut events = Vec::new();
        let mut rows = 0;
        for delivery in &search.delivered {
            match delivery {
                Delivery::Row { row, .. } => {
                    assert!(
                        row.title.contains(&format!("S01E{rows:04}")),
                        "{}",
                        row.title
                    );
                    rows += 1;
                }
                Delivery::Event(event) => {
                    let expected = if event.strategy_id == "empty" { 0 } else { 3 };
                    assert_eq!(rows, expected, "{}", event.strategy_id);
                    assert_eq!(search.rows(Some(&event.strategy_id)).len(), expected);
                    events.push(event.strategy_id.clone());
                    rows = 0;
                }
            }
        }
        assert_eq!(rows, 0);
        assert_eq!(summary.emitted_strategy_ids, events);
        events.sort();
        assert_eq!(events, ["empty", "first", "fourth", "second", "third"]);
    }

    /// Linear memory never shrinks, so its size after a search is the most the
    /// component ever held.
    #[test]
    fn a_handler_that_pushes_its_rows_needs_less_memory() {
        let mut pushed = Vec::new();
        for rows in [100, 1000] {
            let mut request = request("releases");
            request.limit = rows;
            let [list, sink] = [loaded(), loaded_sink()].map(|(mut store, plugin)| {
                search(&mut store, &plugin, &request).unwrap().unwrap();
                assert_eq!(store.data().search.rows(None).len(), rows);
                store.data().memory.bytes
            });
            println!("{rows} rows: {list} bytes of linear memory returned, {sink} pushed");
            assert!(
                sink < list,
                "{rows} rows: {sink} bytes pushed, {list} returned"
            );
            pushed.push(sink);
        }
        assert_eq!(
            pushed[0], pushed[1],
            "what is held does not grow with the rows"
        );
    }

    /// Both handlers push the rows of one provider page. One decodes the page
    /// first; the other holds its body and one row.
    #[test]
    fn a_page_decoded_by_row_needs_less_memory() {
        for rows in [100, 1000] {
            let [whole, by_row] = ["page-decoded-whole", "page-decoded-by-row"].map(|query| {
                let (mut store, plugin) = loaded_sink();
                let mut request = request(query);
                request.limit = rows;
                search(&mut store, &plugin, &request).unwrap().unwrap();
                let search = &store.data().search;
                let titles = titles(&search.rows(None));
                assert_eq!(titles.len(), rows);
                for (number, title) in titles.iter().enumerate() {
                    assert!(title.contains(&format!("S01E{number:04}.")), "{title}");
                }
                store.data().memory.bytes
            });
            println!("{rows} items: {whole} bytes of linear memory decoded whole, {by_row} by row");
            assert!(
                by_row < whole,
                "{rows} items: {by_row} bytes by row, {whole} decoded whole"
            );
        }
    }
}
