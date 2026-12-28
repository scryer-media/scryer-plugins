//! Bindings of `scryer:indexer/indexer-plugin@1.3.0`, for
//! [`scryer_indexer_v1_3_component_main!`](crate::scryer_indexer_v1_3_component_main).
//!
//! The world is indexer 1.2 with the rows of a search as a stream of typed
//! records. A search handler either pushes its rows to a [`RowSink`] or returns
//! them, as on 1.2. The dispatch functions here write what it pushes to a
//! stream, push the rows left in what it returns, and encode the rest.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::task::{Poll, Waker};

use scryer_plugin_sdk::{
    IndexerSearchPluginError, PluginErrorDetails, PluginResult, PluginSearchRequest,
    PluginSearchResponse, PluginSearchResult, PluginSearchStrategyEvent,
    PluginSearchStrategyRequest,
};
use wit_bindgen::StreamWriter;

use crate::JsonError;
use crate::component::{self, RowSink, RowSinkError};
use crate::row_sink::{RowFuture, RowStream};

pub use crate::component_v1_2::dispatch_action;

wit_bindgen::generate!({
    world: "scryer:pdk-rows/row-indexer-plugin@1.0.0",
    path: [
        "wit/payload-v1.0.0",
        "wit/indexer-v1.1.0",
        "wit/indexer-v1.3.0",
        "wit/pdk-rows-v1.0.0",
    ],
    with: {
        "scryer:indexer/host@1.1.0": crate::component::scryer::indexer::host,
        "scryer:indexer/results@1.3.0": generate,
        "scryer:payload/held@1.0.0": crate::held::imports::scryer::payload::held,
    },
    pub_export_macro: true,
});

pub use self::scryer::indexer1_3_0::results;

impl From<component::InvocationError> for InvocationError {
    fn from(error: component::InvocationError) -> Self {
        match error {
            component::InvocationError::Failed => Self::Failed,
            component::InvocationError::Cancelled => Self::Cancelled,
            component::InvocationError::InvalidResponse => Self::InvalidResponse,
        }
    }
}

/// The conversion of one row, which the entry macro writes into the plugin.
pub type ToRow = fn(PluginSearchResult) -> Result<results::SearchRow, JsonError>;

/// [`component::dispatch_search`], with the rows streamed ahead of the reply.
pub async fn dispatch_search<H, F>(
    encoded: Vec<u8>,
    handler: H,
    to_row: ToRow,
) -> Result<Vec<u8>, component::InvocationError>
where
    H: FnOnce(PluginSearchRequest) -> F,
    F: Future<Output = Result<PluginSearchResponse, crate::Error>>,
{
    let handler = async move |request, _: &mut RowSink| handler(request).await;
    dispatch_row_search(encoded, handler, to_row).await
}

/// [`dispatch_search`] for a handler that pushes its rows.
pub async fn dispatch_row_search<H>(
    encoded: Vec<u8>,
    handler: H,
    to_row: ToRow,
) -> Result<Vec<u8>, component::InvocationError>
where
    H: AsyncFnOnce(PluginSearchRequest, &mut RowSink) -> Result<PluginSearchResponse, crate::Error>,
{
    let mut sink = RowSink::streaming(ReplyRows::new(None, to_row, Rc::default()));
    let rows = &mut sink;
    let mut result = component::run_search(encoded, move |request| async move {
        handler(request, rows).await
    })
    .await?;
    finish_rows(&mut sink, &mut result).await?;
    crate::wire::encode(&result).map_err(|_| component::InvocationError::Failed)
}

/// [`component::dispatch_search_plan`], with the rows of each strategy streamed
/// ahead of its event.
pub async fn dispatch_search_plan<H, F>(
    encoded: Vec<u8>,
    max_parallel_strategies: u32,
    handler: H,
    to_row: ToRow,
) -> Result<Vec<u8>, component::InvocationError>
where
    H: Fn(PluginSearchRequest) -> F,
    F: Future<Output = Result<PluginSearchResponse, crate::Error>>,
{
    let handler = async |request, _: &mut RowSink| handler(request).await;
    dispatch_row_search_plan(encoded, max_parallel_strategies, handler, to_row).await
}

/// [`dispatch_search_plan`] for a handler that pushes its rows.
///
/// A strategy sends its event itself, while it still has the [`Turn`] of its
/// rows: the event has to follow them with nothing in between.
pub async fn dispatch_row_search_plan<H>(
    encoded: Vec<u8>,
    max_parallel_strategies: u32,
    handler: H,
    to_row: ToRow,
) -> Result<Vec<u8>, component::InvocationError>
where
    H: AsyncFn(PluginSearchRequest, &mut RowSink) -> Result<PluginSearchResponse, crate::Error>,
{
    let lane = Rc::new(Lane::default());
    let handler = &handler;
    let run = |strategy: PluginSearchStrategyRequest| {
        let lane = Rc::clone(&lane);
        async move {
            let strategy_id = strategy.strategy_id;
            let stream = ReplyRows::new(Some(strategy_id.clone()), to_row, lane);
            let mut sink = RowSink::streaming(stream);
            let mut result =
                component::to_plugin_result(handler(strategy.request, &mut sink).await);
            finish_rows(&mut sink, &mut result).await?;
            let event = PluginSearchStrategyEvent {
                strategy_id,
                result,
            };
            component::emit_strategy_event(&event)
                .await
                .map_err(|_| component::InvocationError::Cancelled)?;
            Ok(event.strategy_id)
        }
    };
    component::run_search_plan(encoded, max_parallel_strategies, run, std::future::ready).await
}

/// Pushes the rows left in a reply after the handler's own, and closes the
/// stream.
async fn finish_rows(
    sink: &mut RowSink,
    result: &mut PluginResult<PluginSearchResponse>,
) -> Result<(), component::InvocationError> {
    for row in take_rows(result) {
        if sink.push(row).await.is_err() {
            // `finish` says why.
            break;
        }
    }
    sink.finish().await.map_err(|ended| match ended {
        RowSinkError::HostStopped => component::InvocationError::Cancelled,
        RowSinkError::UnwritableRow => component::InvocationError::Failed,
    })
}

/// Moves the rows out of a reply: those of a complete search, or the partial
/// ones in the details of its error.
fn take_rows(result: &mut PluginResult<PluginSearchResponse>) -> Vec<PluginSearchResult> {
    let response = match result {
        PluginResult::Ok(response) => response,
        PluginResult::Err(error) => match &mut error.details {
            Some(PluginErrorDetails::IndexerSearch(IndexerSearchPluginError::PartialResults {
                response,
                ..
            })) => response.as_mut(),
            Some(PluginErrorDetails::IndexerSearch(
                IndexerSearchPluginError::Deferred { .. }
                | IndexerSearchPluginError::InvalidResponse { .. },
            ))
            | None => return Vec::new(),
        },
    };
    std::mem::take(&mut response.results)
}

/// Gives the strategies of a plan their turn at `accept-rows`. Everything runs
/// on the one thread of the component.
#[derive(Default)]
struct Lane {
    taken: Cell<bool>,
    waiting: RefCell<Vec<Waker>>,
}

/// The right to send one reply or event with its rows, until it is dropped.
struct Turn(Rc<Lane>);

impl Lane {
    fn try_take(self: &Rc<Self>) -> Option<Turn> {
        (!self.taken.replace(true)).then(|| Turn(Rc::clone(self)))
    }

    async fn take(self: &Rc<Self>) -> Turn {
        std::future::poll_fn(|context| {
            if let Some(turn) = self.try_take() {
                return Poll::Ready(turn);
            }
            let mut waiting = self.waiting.borrow_mut();
            if !waiting.iter().any(|waker| waker.will_wake(context.waker())) {
                waiting.push(context.waker().clone());
            }
            Poll::Pending
        })
        .await
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.taken.set(false);
        let waiting = std::mem::take(&mut *self.0.waiting.borrow_mut());
        for waker in waiting {
            waker.wake();
        }
    }
}

/// The rows of one reply or strategy event.
///
/// The stream is opened by the first row, so a reply without rows makes no
/// `accept-rows` call.
///
/// Peak memory: one row, in the form that crosses to the host, on top of what
/// the handler holds. Each row is moved, converted and freed before the next.
/// While another strategy has its turn the rows wait here instead, which is no
/// more than a handler that returns them all holds; so a strategy is never
/// slowed down by another one that streams. The rows are never written as JSON,
/// which would add a document of the size of all of them here and a second one
/// in the host.
struct ReplyRows {
    strategy: Option<String>,
    to_row: ToRow,
    lane: Rc<Lane>,
    waiting: Vec<PluginSearchResult>,
    writer: Option<StreamWriter<results::SearchRow>>,
    turn: Option<Turn>,
}

impl ReplyRows {
    fn new(strategy: Option<String>, to_row: ToRow, lane: Rc<Lane>) -> Self {
        Self {
            strategy,
            to_row,
            lane,
            waiting: Vec::new(),
            writer: None,
            turn: None,
        }
    }

    /// Writes one row. The turn is this reply's.
    async fn send(&mut self, row: PluginSearchResult) -> Result<(), RowSinkError> {
        let row = (self.to_row)(row).map_err(|_| RowSinkError::UnwritableRow)?;
        let writer = match &mut self.writer {
            Some(writer) => writer,
            closed => {
                let (writer, reader) = wit_stream::new();
                results::accept_rows(self.strategy.as_deref(), reader);
                closed.insert(writer)
            }
        };
        match writer.write_one(row).await {
            None => Ok(()),
            Some(_) => Err(RowSinkError::HostStopped),
        }
    }

    async fn send_waiting(&mut self) -> Result<(), RowSinkError> {
        for row in std::mem::take(&mut self.waiting) {
            self.send(row).await?;
        }
        Ok(())
    }
}

impl RowStream for ReplyRows {
    fn write(&mut self, row: PluginSearchResult) -> RowFuture<'_> {
        Box::pin(async move {
            if self.turn.is_none() {
                self.turn = self.lane.try_take();
            }
            if self.turn.is_none() {
                self.waiting.push(row);
                return Ok(());
            }
            self.send_waiting().await?;
            self.send(row).await
        })
    }

    /// The turn stays this reply's until the sink is dropped, so that the event
    /// can follow the rows.
    fn finish(&mut self) -> RowFuture<'_> {
        Box::pin(async move {
            if self.turn.is_none() {
                self.turn = Some(self.lane.take().await);
            }
            self.send_waiting().await?;
            self.writer = None;
            Ok(())
        })
    }
}

/// Writes `__scryer_search_row`, a [`ToRow`], into the plugin.
///
/// It is a macro because `PluginSearchResult` is complete only from SDK 3.24,
/// which the plugin has and this crate does not require. No pattern leaves a
/// field or a variant out, so a plugin that takes an SDK with a new one does not
/// compile until the contract carries it.
///
/// A ratio that is not a finite number has no JSON form, and is absent here as
/// it is there.
#[doc(hidden)]
#[macro_export]
macro_rules! __scryer_search_row {
    () => {
        fn __scryer_search_row(
            result: $crate::sdk::PluginSearchResult,
        ) -> ::std::result::Result<$crate::component_v1_3::results::SearchRow, $crate::JsonError> {
            use $crate::component_v1_3::results as row;
            use $crate::sdk;

            fn attribute(attribute: sdk::PluginReleaseAttribute) -> row::ReleaseAttribute {
                let sdk::PluginReleaseAttribute {
                    origin,
                    namespace,
                    namespace_uri,
                    name,
                    value,
                } = attribute;
                row::ReleaseAttribute {
                    origin: match origin {
                        sdk::PluginReleaseAttributeOrigin::Attribute => {
                            row::AttributeOrigin::Attribute
                        }
                        sdk::PluginReleaseAttributeOrigin::Element => row::AttributeOrigin::Element,
                    },
                    namespace,
                    namespace_uri,
                    name,
                    value,
                }
            }

            fn resource(resource: sdk::PluginHttpResource) -> row::HttpResource {
                let sdk::PluginHttpResource {
                    transport,
                    role,
                    url,
                    expires_at,
                    headers,
                    auth_ref,
                    size_bytes,
                    size_estimate,
                    validators,
                    container,
                    video,
                    audio,
                    subtitle,
                    separate_tracks,
                    range_support,
                } = resource;
                let sdk::PluginHttpValidators {
                    etag,
                    last_modified,
                    checksum,
                } = validators;
                row::HttpResource {
                    transport: match transport {
                        sdk::HttpTransport::ProviderPage => row::HttpTransport::ProviderPage,
                        sdk::HttpTransport::DirectFile => row::HttpTransport::DirectFile,
                        sdk::HttpTransport::Hls => row::HttpTransport::Hls,
                        sdk::HttpTransport::Dash => row::HttpTransport::Dash,
                    },
                    role: match role {
                        sdk::HttpResourceRole::Video => row::HttpResourceRole::Video,
                        sdk::HttpResourceRole::Audio => row::HttpResourceRole::Audio,
                        sdk::HttpResourceRole::Muxed => row::HttpResourceRole::Muxed,
                        sdk::HttpResourceRole::Subtitle => row::HttpResourceRole::Subtitle,
                        sdk::HttpResourceRole::Thumbnail => row::HttpResourceRole::Thumbnail,
                    },
                    url,
                    expires_at,
                    headers: headers
                        .into_iter()
                        .map(|sdk::PluginHttpHeader { name, value }| row::HttpHeader {
                            name,
                            value,
                        })
                        .collect(),
                    auth_ref,
                    size_bytes,
                    size_estimate,
                    validators: row::HttpValidators {
                        etag,
                        last_modified,
                        checksum,
                    },
                    container,
                    video: video.map(
                        |sdk::PluginHttpVideoTrack {
                             codec,
                             width,
                             height,
                             fps,
                             bitrate,
                         }| row::HttpVideoTrack {
                            codec,
                            width,
                            height,
                            fps: fps.filter(|fps| fps.is_finite()),
                            bitrate,
                        },
                    ),
                    audio: audio.map(
                        |sdk::PluginHttpAudioTrack {
                             codec,
                             language,
                             role,
                             channels,
                             bitrate,
                         }| row::HttpAudioTrack {
                            codec,
                            language,
                            role: role.map(|role| match role {
                                sdk::HttpAudioRole::Original => row::HttpAudioRole::Original,
                                sdk::HttpAudioRole::Dubbed => row::HttpAudioRole::Dubbed,
                                sdk::HttpAudioRole::AudioDescription => {
                                    row::HttpAudioRole::AudioDescription
                                }
                                sdk::HttpAudioRole::Commentary => row::HttpAudioRole::Commentary,
                            }),
                            channels,
                            bitrate,
                        },
                    ),
                    subtitle: subtitle.map(
                        |sdk::PluginHttpSubtitleTrack {
                             language,
                             role,
                             format,
                         }| row::HttpSubtitleTrack {
                            language,
                            role: role.map(|role| match role {
                                sdk::HttpSubtitleRole::Normal => row::HttpSubtitleRole::Normal,
                                sdk::HttpSubtitleRole::Sdh => row::HttpSubtitleRole::Sdh,
                                sdk::HttpSubtitleRole::Forced => row::HttpSubtitleRole::Forced,
                            }),
                            format,
                        },
                    ),
                    separate_tracks,
                    range_support: match range_support {
                        sdk::HttpRangeSupport::KnownYes => row::HttpRangeSupport::KnownYes,
                        sdk::HttpRangeSupport::KnownNo => row::HttpRangeSupport::KnownNo,
                        sdk::HttpRangeSupport::Unknown => row::HttpRangeSupport::Unknown,
                    },
                }
            }

            fn http_release(release: sdk::PluginHttpRelease) -> row::HttpRelease {
                let sdk::PluginHttpRelease {
                    provider,
                    item_id,
                    page_url,
                    duration_seconds,
                    channel,
                    availability,
                    rights_window,
                    playlist,
                    resources,
                    resolve,
                } = release;
                row::HttpRelease {
                    provider,
                    item_id,
                    page_url,
                    duration_seconds,
                    channel: channel
                        .map(|sdk::PluginHttpChannel { id, name }| row::HttpChannel { id, name }),
                    availability: match availability {
                        sdk::HttpAvailability::Available => row::HttpAvailability::Available,
                        sdk::HttpAvailability::Expired => row::HttpAvailability::Expired,
                        sdk::HttpAvailability::GeoRestricted => {
                            row::HttpAvailability::GeoRestricted
                        }
                        sdk::HttpAvailability::AuthRequired => row::HttpAvailability::AuthRequired,
                        sdk::HttpAvailability::Drm => row::HttpAvailability::Drm,
                        sdk::HttpAvailability::Removed => row::HttpAvailability::Removed,
                        sdk::HttpAvailability::Live => row::HttpAvailability::Live,
                        sdk::HttpAvailability::Upcoming => row::HttpAvailability::Upcoming,
                        sdk::HttpAvailability::Unknown => row::HttpAvailability::Unknown,
                    },
                    rights_window: rights_window.map(
                        |sdk::PluginHttpRightsWindow { starts_at, ends_at }| {
                            row::HttpRightsWindow { starts_at, ends_at }
                        },
                    ),
                    playlist: playlist.map(
                        |sdk::PluginHttpPlaylistPosition { id, index, count }| {
                            row::HttpPlaylistPosition { id, index, count }
                        },
                    ),
                    resources: resources.into_iter().map(resource).collect(),
                    resolve: resolve.map(
                        |sdk::PluginHttpResolve {
                             action,
                             ttl_seconds,
                         }| row::HttpResolve {
                            action,
                            ttl_seconds,
                        },
                    ),
                }
            }

            let finite =
                |ratio: ::std::option::Option<f64>| ratio.filter(|ratio| ratio.is_finite());
            let sdk::PluginSearchResult {
                title,
                attributes,
                link,
                download_url,
                size_bytes,
                published_at,
                grabs,
                languages,
                thumbs_up,
                thumbs_down,
                subtitles,
                password_hint,
                protected,
                provider_extra,
                guid,
                info_url,
                source_kind,
                protocol,
                external_ids,
                categories,
                provider_categories,
                magnet_url,
                info_hash_v1,
                info_hash_v2,
                seeders,
                peers,
                leechers,
                download_volume_factor,
                upload_volume_factor,
                origin,
                source,
                container,
                codec,
                resolution,
                indexer_flags,
                comment_url,
                minimum_seed_ratio,
                minimum_seed_time_minutes,
                season_pack_seed_ratio,
                season_pack_seed_time_minutes,
                http,
            } = result;
            ::std::result::Result::Ok(row::SearchRow {
                title,
                attributes: attributes.into_iter().map(attribute).collect(),
                link,
                download_url,
                size_bytes,
                published_at,
                grabs,
                languages,
                thumbs_up,
                thumbs_down,
                subtitles,
                password_hint,
                protected,
                provider_extra: provider_extra
                    .into_iter()
                    .map(|(key, value)| {
                        $crate::json::to_string(&value).map(|json| row::ExtraValue { key, json })
                    })
                    .collect::<::std::result::Result<_, _>>()?,
                guid,
                info_url,
                source_kind: source_kind.map(|kind| match kind {
                    sdk::IndexerSourceKind::Generic => row::SourceKind::Generic,
                    sdk::IndexerSourceKind::Usenet => row::SourceKind::Usenet,
                    sdk::IndexerSourceKind::Torrent => row::SourceKind::Torrent,
                    sdk::IndexerSourceKind::Http => row::SourceKind::Http,
                }),
                protocol: protocol.map(|protocol| match protocol {
                    sdk::IndexerProtocol::Usenet => row::Protocol::Usenet,
                    sdk::IndexerProtocol::Torrent => row::Protocol::Torrent,
                    sdk::IndexerProtocol::Http => row::Protocol::Http,
                    sdk::IndexerProtocol::Mixed => row::Protocol::Mixed,
                    sdk::IndexerProtocol::Unknown => row::Protocol::Unknown,
                }),
                external_ids: external_ids
                    .into_iter()
                    .map(|(key, value)| row::ExternalId { key, value })
                    .collect(),
                categories,
                provider_categories,
                magnet_url,
                info_hash_v1,
                info_hash_v2,
                seeders,
                peers,
                leechers,
                download_volume_factor: finite(download_volume_factor),
                upload_volume_factor: finite(upload_volume_factor),
                origin,
                source,
                container,
                codec,
                resolution,
                indexer_flags,
                comment_url,
                minimum_seed_ratio: finite(minimum_seed_ratio),
                minimum_seed_time_minutes,
                season_pack_seed_ratio: finite(season_pack_seed_ratio),
                season_pack_seed_time_minutes,
                http: http.map(http_release),
            })
        }
    };
}

#[cfg(test)]
mod tests {
    use scryer_plugin_sdk::{IndexerSearchIncompleteReason, PluginError, PluginErrorCode};

    use super::*;

    fn page() -> PluginSearchResponse {
        PluginSearchResponse {
            results: vec![PluginSearchResult {
                title: "Example.Show.S01E01".into(),
                ..PluginSearchResult::default()
            }],
            api_current: Some(3),
            ..PluginSearchResponse::default()
        }
    }

    fn failed(details: Option<IndexerSearchPluginError>) -> PluginResult<PluginSearchResponse> {
        PluginResult::Err(PluginError {
            code: PluginErrorCode::Temporary,
            public_message: "incomplete".into(),
            debug_message: None,
            retry_after_seconds: None,
            details: details.map(PluginErrorDetails::IndexerSearch),
        })
    }

    /// The titles taken, and the reply left behind as JSON.
    fn taken(mut result: PluginResult<PluginSearchResponse>) -> (Vec<String>, serde_json::Value) {
        let rows = take_rows(&mut result);
        (
            rows.into_iter().map(|row| row.title).collect(),
            serde_json::to_value(&result).unwrap(),
        )
    }

    #[test]
    fn the_rows_of_a_reply_are_taken_and_the_rest_stays() {
        let (titles, left) = taken(PluginResult::Ok(page()));
        assert_eq!(titles, ["Example.Show.S01E01"]);
        assert_eq!(left["ok"]["results"], serde_json::json!([]));
        assert_eq!(left["ok"]["api_current"], 3);
    }

    #[test]
    fn partial_rows_are_taken_out_of_the_error() {
        let (titles, left) = taken(failed(Some(IndexerSearchPluginError::PartialResults {
            response: Box::new(page()),
            reason: IndexerSearchIncompleteReason::RateLimited,
            retry_after_seconds: Some(30),
        })));
        assert_eq!(titles, ["Example.Show.S01E01"]);
        let left = left["err"]["details"].to_string();
        assert!(left.contains(r#""results":[]"#), "{left}");
        assert!(left.contains(r#""api_current":3"#), "{left}");
        assert!(left.contains(r#""retry_after_seconds":30"#), "{left}");
    }

    #[test]
    fn an_error_without_rows_has_none() {
        assert!(taken(failed(None)).0.is_empty());
        let deferred = IndexerSearchPluginError::Deferred {
            reason: IndexerSearchIncompleteReason::RateLimited,
            retry_after_seconds: None,
        };
        assert!(taken(failed(Some(deferred))).0.is_empty());
    }

    /// Counts how often it is woken.
    #[derive(Default)]
    struct Woken(std::sync::atomic::AtomicUsize);

    impl std::task::Wake for Woken {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn a_turn_is_one_at_a_time_and_its_end_wakes_the_others() {
        let woken = std::sync::Arc::new(Woken::default());
        let waker = Waker::from(std::sync::Arc::clone(&woken));
        let mut context = std::task::Context::from_waker(&waker);
        let lane = Rc::new(Lane::default());

        let first = lane.try_take().unwrap();
        assert!(lane.try_take().is_none());
        let mut second = std::pin::pin!(lane.take());
        assert!(second.as_mut().poll(&mut context).is_pending());
        assert!(second.as_mut().poll(&mut context).is_pending());

        drop(first);
        assert_eq!(woken.0.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(second.as_mut().poll(&mut context).is_ready());
        // The turn that was polled out is dropped again.
        assert!(lane.try_take().is_some());
    }
}
