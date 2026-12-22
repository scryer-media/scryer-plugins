//! The download-client command surface as a table of typed functions.
//!
//! A client implements one function per operation. The bridge hands each one the
//! SDK request it was sent, owned, and returns its typed result, so an add
//! request's torrent or NZB reaches the client without a copy. It is
//! PDK-owned so every client has the same exact completed-download lookup and
//! no one reintroduces a raw path API.

use std::collections::HashMap;

use crate::sdk::{
    self, PluginCompletedDownload, PluginDownloadClientAddRequest, PluginDownloadClientAddResponse,
    PluginDownloadClientControlRequest, PluginDownloadClientMarkImportedRequest,
    PluginDownloadClientStatus, PluginDownloadItem, PluginDownloadListRecentCompletedRequest,
    PluginDownloadScopedListRequest, PluginDownloadScopedListResponse,
    PluginDownloadScopedRecentCompletedRequest, PluginResult,
};
use crate::{
    PluginDownloadClientCommand, PluginDownloadClientCommandResult,
    PluginDownloadGetCompletedRequest,
};

/// The answer to a listing limited to some categories.
pub type ScopedListResult<T> = PluginResult<PluginDownloadScopedListResponse<T>>;

/// Lists the downloads completed most recently, up to the requested limit.
pub type ListRecentCompleted =
    fn(PluginDownloadListRecentCompletedRequest) -> PluginResult<Vec<PluginCompletedDownload>>;

/// The operations of one download client.
///
/// A function that fails returns its own [`PluginError`](sdk::PluginError). One
/// written against [`FnResult`](crate::FnResult) returns
/// [`to_plugin_result(..)`](crate::to_plugin_result).
#[derive(Clone, Copy)]
pub struct DownloadClientFunctions {
    pub add: fn(PluginDownloadClientAddRequest) -> PluginResult<PluginDownloadClientAddResponse>,
    pub list_queue: fn() -> PluginResult<Vec<PluginDownloadItem>>,
    /// Downloads the client moved out of its queue. The bridge adds the failed
    /// ones to the queue listing. A client whose queue already holds them
    /// returns an empty list.
    pub list_history: fn() -> PluginResult<Vec<PluginDownloadItem>>,
    pub list_completed: fn() -> PluginResult<Vec<PluginCompletedDownload>>,
    /// `None` answers with the whole completed list.
    pub list_recent_completed: Option<ListRecentCompleted>,
    /// `Some` for a client whose descriptor declares
    /// `category_scoped_feedback`. With `None` a scoped listing is answered
    /// with `Unsupported`.
    pub scoped: Option<ScopedDownloadListings>,
    pub control: fn(PluginDownloadClientControlRequest) -> PluginResult<()>,
    pub mark_imported: fn(PluginDownloadClientMarkImportedRequest) -> PluginResult<()>,
    /// `None` answers with success and changes nothing.
    pub mark_imported_non_destructive:
        Option<fn(PluginDownloadClientMarkImportedRequest) -> PluginResult<()>>,
    pub status: fn() -> PluginResult<PluginDownloadClientStatus>,
    pub test_connection: fn() -> PluginResult<String>,
}

/// The listings of a client that can limit them to some categories.
#[derive(Clone, Copy)]
pub struct ScopedDownloadListings {
    pub list_queue: fn(PluginDownloadScopedListRequest) -> ScopedListResult<PluginDownloadItem>,
    pub list_completed:
        fn(PluginDownloadScopedListRequest) -> ScopedListResult<PluginCompletedDownload>,
    pub list_recent_completed:
        fn(PluginDownloadScopedRecentCompletedRequest) -> ScopedListResult<PluginCompletedDownload>,
}

/// Dispatch one download-client command against a function table.
///
/// Public because the bridge is transport-independent: a client hands it to
/// [`crate::scryer_download_client_component_main!`] as its handler, so the
/// operation semantics (merged failed history, scoped listings,
/// non-destructive mark-imported) stay in exactly one place.
pub fn bridge_download_client_command(
    functions: &DownloadClientFunctions,
    command: PluginDownloadClientCommand,
) -> PluginDownloadClientCommandResult {
    use PluginDownloadClientCommand as Command;
    use PluginDownloadClientCommandResult as Answer;

    match command {
        Command::Add(request) => Answer::Add((functions.add)(request)),
        Command::ListQueue => Answer::ListQueue(list_queue_with_failed_history(functions)),
        Command::ListQueueScoped(request) => Answer::ListQueueScoped(
            functions
                .scoped
                .map_or_else(scope_unsupported, |scoped| (scoped.list_queue)(request)),
        ),
        Command::ListHistory => Answer::ListHistory((functions.list_completed)()),
        Command::ListHistoryScoped(request) => Answer::ListHistoryScoped(
            functions
                .scoped
                .map_or_else(scope_unsupported, |scoped| (scoped.list_completed)(request)),
        ),
        Command::ListCompleted => Answer::ListCompleted((functions.list_completed)()),
        Command::ListCompletedScoped(request) => Answer::ListCompletedScoped(
            functions
                .scoped
                .map_or_else(scope_unsupported, |scoped| (scoped.list_completed)(request)),
        ),
        Command::ListRecentCompleted(request) => {
            Answer::ListRecentCompleted(functions.list_recent_completed.map_or_else(
                || (functions.list_completed)(),
                |list_recent_completed| list_recent_completed(request),
            ))
        }
        Command::ListRecentCompletedScoped(request) => Answer::ListRecentCompletedScoped(
            functions.scoped.map_or_else(scope_unsupported, |scoped| {
                (scoped.list_recent_completed)(request)
            }),
        ),
        Command::GetCompleted(PluginDownloadGetCompletedRequest { client_item_id }) => {
            Answer::GetCompleted(match (functions.list_completed)() {
                PluginResult::Ok(downloads) => PluginResult::Ok(
                    downloads
                        .into_iter()
                        .find(|download| download.client_item_id == client_item_id),
                ),
                PluginResult::Err(error) => PluginResult::Err(error),
            })
        }
        Command::Control(request) => Answer::Control((functions.control)(request)),
        Command::MarkImported(request) => Answer::MarkImported((functions.mark_imported)(request)),
        Command::MarkImportedNonDestructive(request) => {
            Answer::MarkImportedNonDestructive(functions.mark_imported_non_destructive.map_or_else(
                || PluginResult::Ok(()),
                |mark_imported| mark_imported(request),
            ))
        }
        Command::Status => Answer::Status((functions.status)()),
        Command::TestConnection => Answer::TestConnection((functions.test_connection)()),
    }
}

fn scope_unsupported<T>() -> PluginResult<T> {
    PluginResult::Err(
        crate::error::plugin_error(
            sdk::PluginErrorCode::Unsupported,
            "this download client does not list downloads by category",
        )
        .build(),
    )
}

fn list_queue_with_failed_history(
    functions: &DownloadClientFunctions,
) -> PluginResult<Vec<PluginDownloadItem>> {
    let queue = match (functions.list_queue)() {
        PluginResult::Ok(items) => items,
        PluginResult::Err(error) => return PluginResult::Err(error),
    };
    let failed_history = match (functions.list_history)() {
        PluginResult::Ok(items) => items,
        PluginResult::Err(_) => return PluginResult::Ok(queue),
    };

    let mut items = Vec::with_capacity(queue.len() + failed_history.len());
    let mut positions = HashMap::new();
    for item in queue {
        if let Some(position) = positions.get(&item.client_item_id).copied() {
            items[position] = item;
        } else {
            positions.insert(item.client_item_id.clone(), items.len());
            items.push(item);
        }
    }
    for item in failed_history.into_iter().filter(|item| {
        matches!(
            item.state,
            sdk::DownloadItemState::Failed | sdk::DownloadItemState::Error
        )
    }) {
        if let Some(position) = positions.get(&item.client_item_id).copied() {
            items[position] = item;
        } else {
            positions.insert(item.client_item_id.clone(), items.len());
            items.push(item);
        }
    }

    PluginResult::Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unused<T>() -> PluginResult<T> {
        unreachable!("unused bridge function")
    }

    fn unused_with<R, T>(_: R) -> PluginResult<T> {
        unreachable!("unused bridge function")
    }

    /// A table in which every call fails the test.
    fn functions() -> DownloadClientFunctions {
        DownloadClientFunctions {
            add: unused_with,
            list_queue: unused,
            list_history: unused,
            list_completed: unused,
            list_recent_completed: None,
            scoped: None,
            control: unused_with,
            mark_imported: unused_with,
            mark_imported_non_destructive: None,
            status: unused,
            test_connection: unused,
        }
    }

    fn completed(client_item_id: &str) -> PluginCompletedDownload {
        PluginCompletedDownload {
            client_item_id: client_item_id.to_string(),
            download_id: None,
            info_hash: None,
            name: client_item_id.to_string(),
            release_name: None,
            dest_dir: "/downloads".to_string(),
            category: None,
            output_kind: None,
            content_paths: Vec::new(),
            size_bytes: None,
            completed_at: None,
            parameters: Vec::new(),
            subtitle_paths: Vec::new(),
        }
    }

    fn two_completed() -> PluginResult<Vec<PluginCompletedDownload>> {
        PluginResult::Ok(vec![completed("first"), completed("second")])
    }

    fn item(
        client_item_id: &str,
        state: sdk::DownloadItemState,
        message: Option<&str>,
    ) -> PluginDownloadItem {
        PluginDownloadItem {
            client_item_id: client_item_id.to_string(),
            download_id: None,
            info_hash: None,
            title: client_item_id.to_string(),
            state,
            message: message.map(str::to_string),
            category: None,
            remote_output_path: None,
            torrent: None,
            total_size_bytes: None,
            remaining_size_bytes: None,
            eta_seconds: None,
            progress_percent: None,
            can_move_files: None,
            can_remove: None,
            removed: None,
            raw_state: None,
            completed_at: None,
            http: None,
            added_at: None,
        }
    }

    fn mark_imported_request() -> PluginDownloadClientMarkImportedRequest {
        PluginDownloadClientMarkImportedRequest {
            client_item_id: "ABCDEF".to_string(),
            info_hash: None,
            title_id: None,
            title_name: None,
            category: None,
            post_import_isolation: Vec::new(),
            imported_path: None,
            download_path: None,
        }
    }

    fn scope() -> sdk::PluginDownloadFeedbackScope {
        sdk::PluginDownloadFeedbackScope {
            categories: vec!["Movies".to_string()],
        }
    }

    fn scoped_commands() -> [PluginDownloadClientCommand; 4] {
        let request = || PluginDownloadScopedListRequest { scope: scope() };
        [
            PluginDownloadClientCommand::ListQueueScoped(request()),
            PluginDownloadClientCommand::ListHistoryScoped(request()),
            PluginDownloadClientCommand::ListCompletedScoped(request()),
            PluginDownloadClientCommand::ListRecentCompletedScoped(
                PluginDownloadScopedRecentCompletedRequest {
                    limit: 25,
                    scope: scope(),
                },
            ),
        ]
    }

    #[test]
    fn scoped_listings_receive_the_scope_and_keep_their_failures() {
        fn queue(request: PluginDownloadScopedListRequest) -> ScopedListResult<PluginDownloadItem> {
            assert_eq!(request.scope, scope());
            PluginResult::Ok(PluginDownloadScopedListResponse {
                items: Vec::new(),
                failures: vec![sdk::PluginDownloadScopeFailure {
                    category: "Movies".to_string(),
                    error: crate::plugin_error(sdk::PluginErrorCode::Temporary, "busy").build(),
                }],
            })
        }
        fn listed(
            request: PluginDownloadScopedListRequest,
        ) -> ScopedListResult<PluginCompletedDownload> {
            assert_eq!(request.scope, scope());
            PluginResult::Ok(PluginDownloadScopedListResponse {
                items: vec![completed("all")],
                failures: Vec::new(),
            })
        }
        fn recent(
            request: PluginDownloadScopedRecentCompletedRequest,
        ) -> ScopedListResult<PluginCompletedDownload> {
            assert_eq!(request.scope, scope());
            assert_eq!(request.limit, 25);
            PluginResult::Ok(PluginDownloadScopedListResponse {
                items: vec![completed("recent")],
                failures: Vec::new(),
            })
        }
        let functions = DownloadClientFunctions {
            scoped: Some(ScopedDownloadListings {
                list_queue: queue,
                list_completed: listed,
                list_recent_completed: recent,
            }),
            ..functions()
        };
        let [queue, history, listed, recent] =
            scoped_commands().map(|command| bridge_download_client_command(&functions, command));

        let PluginDownloadClientCommandResult::ListQueueScoped(PluginResult::Ok(queue)) = queue
        else {
            panic!("expected the scoped queue");
        };
        assert_eq!(queue.failures.len(), 1);
        assert_eq!(queue.failures[0].category, "Movies");
        assert!(matches!(
            history,
            PluginDownloadClientCommandResult::ListHistoryScoped(PluginResult::Ok(response))
                if response.items[0].client_item_id == "all"
        ));
        assert!(matches!(
            listed,
            PluginDownloadClientCommandResult::ListCompletedScoped(PluginResult::Ok(response))
                if response.items[0].client_item_id == "all"
        ));
        assert!(matches!(
            recent,
            PluginDownloadClientCommandResult::ListRecentCompletedScoped(PluginResult::Ok(response))
                if response.items[0].client_item_id == "recent"
        ));
    }

    /// An unscoped list must never pass for a scoped one.
    #[test]
    fn a_client_without_scoped_listings_refuses_them() {
        use PluginDownloadClientCommandResult as Answer;

        for command in scoped_commands() {
            let error = match bridge_download_client_command(&functions(), command) {
                Answer::ListQueueScoped(PluginResult::Err(error))
                | Answer::ListHistoryScoped(PluginResult::Err(error))
                | Answer::ListCompletedScoped(PluginResult::Err(error))
                | Answer::ListRecentCompletedScoped(PluginResult::Err(error)) => error,
                other => panic!("expected a refusal, got {other:?}"),
            };
            assert_eq!(error.code, sdk::PluginErrorCode::Unsupported);
        }
    }

    #[test]
    fn list_queue_merges_failed_history_with_terminal_state_precedence() {
        fn queue() -> PluginResult<Vec<PluginDownloadItem>> {
            PluginResult::Ok(vec![
                item("failed-item", sdk::DownloadItemState::Downloading, None),
                item("active-item", sdk::DownloadItemState::Downloading, None),
            ])
        }
        fn history() -> PluginResult<Vec<PluginDownloadItem>> {
            PluginResult::Ok(vec![
                item(
                    "failed-item",
                    sdk::DownloadItemState::Failed,
                    Some("terminal reason"),
                ),
                item(
                    "error-item",
                    sdk::DownloadItemState::Error,
                    Some("error reason"),
                ),
                item("completed-item", sdk::DownloadItemState::Completed, None),
            ])
        }
        let functions = DownloadClientFunctions {
            list_queue: queue,
            list_history: history,
            ..functions()
        };
        let PluginDownloadClientCommandResult::ListQueue(PluginResult::Ok(items)) =
            bridge_download_client_command(&functions, PluginDownloadClientCommand::ListQueue)
        else {
            panic!("expected the queue");
        };
        let seen: Vec<_> = items
            .iter()
            .map(|item| {
                (
                    item.client_item_id.as_str(),
                    &item.state,
                    item.message.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                (
                    "failed-item",
                    &sdk::DownloadItemState::Failed,
                    Some("terminal reason")
                ),
                ("active-item", &sdk::DownloadItemState::Downloading, None),
                (
                    "error-item",
                    &sdk::DownloadItemState::Error,
                    Some("error reason")
                ),
            ]
        );
    }

    #[test]
    fn a_failing_history_does_not_hide_the_queue() {
        fn queue() -> PluginResult<Vec<PluginDownloadItem>> {
            PluginResult::Ok(vec![item(
                "active-item",
                sdk::DownloadItemState::Downloading,
                None,
            )])
        }
        fn history() -> PluginResult<Vec<PluginDownloadItem>> {
            scope_unsupported()
        }
        let functions = DownloadClientFunctions {
            list_queue: queue,
            list_history: history,
            ..functions()
        };
        assert!(matches!(
            bridge_download_client_command(&functions, PluginDownloadClientCommand::ListQueue),
            PluginDownloadClientCommandResult::ListQueue(PluginResult::Ok(items))
                if items.len() == 1
        ));
    }

    #[test]
    fn plugin_errors_cross_the_bridge_structured_or_classified() {
        fn rejecting(_: PluginDownloadClientMarkImportedRequest) -> PluginResult<()> {
            crate::to_plugin_result(
                crate::plugin_error(
                    crate::codes::DOWNLOAD_REJECTED,
                    "the client refused the item",
                )
                .err(),
            )
        }
        fn unreachable_status() -> PluginResult<PluginDownloadClientStatus> {
            crate::to_plugin_result(Err(crate::Error::new(crate::runtime::HostError::Transport)))
        }
        let functions = DownloadClientFunctions {
            mark_imported: rejecting,
            status: unreachable_status,
            ..functions()
        };
        let PluginDownloadClientCommandResult::MarkImported(PluginResult::Err(error)) =
            bridge_download_client_command(
                &functions,
                PluginDownloadClientCommand::MarkImported(mark_imported_request()),
            )
        else {
            panic!("expected the plugin's own error");
        };
        assert_eq!(
            error.code,
            sdk::PluginErrorCode::from(crate::codes::DOWNLOAD_REJECTED)
        );
        assert_eq!(error.public_message, "the client refused the item");

        let PluginDownloadClientCommandResult::Status(PluginResult::Err(error)) =
            bridge_download_client_command(&functions, PluginDownloadClientCommand::Status)
        else {
            panic!("expected a classified error");
        };
        assert_eq!(error.code, sdk::PluginErrorCode::UpstreamUnavailable);
    }

    #[test]
    fn unsupported_non_destructive_mark_is_a_safe_no_op() {
        assert!(matches!(
            bridge_download_client_command(
                &functions(),
                PluginDownloadClientCommand::MarkImportedNonDestructive(mark_imported_request()),
            ),
            PluginDownloadClientCommandResult::MarkImportedNonDestructive(PluginResult::Ok(()))
        ));
    }

    /// `list_history` holds queue items and would fail the test if called.
    #[test]
    fn list_history_uses_completed_download_shape() {
        let functions = DownloadClientFunctions {
            list_completed: two_completed,
            ..functions()
        };
        assert!(matches!(
            bridge_download_client_command(&functions, PluginDownloadClientCommand::ListHistory),
            PluginDownloadClientCommandResult::ListHistory(PluginResult::Ok(downloads))
                if downloads.len() == 2
        ));
    }

    #[test]
    fn recent_completed_falls_back_to_the_whole_list() {
        fn recent(
            request: PluginDownloadListRecentCompletedRequest,
        ) -> PluginResult<Vec<PluginCompletedDownload>> {
            assert_eq!(request.limit, 1);
            PluginResult::Ok(vec![completed("recent")])
        }
        let command = || {
            PluginDownloadClientCommand::ListRecentCompleted(
                PluginDownloadListRecentCompletedRequest { limit: 1 },
            )
        };
        let whole = DownloadClientFunctions {
            list_completed: two_completed,
            ..functions()
        };
        assert!(matches!(
            bridge_download_client_command(&whole, command()),
            PluginDownloadClientCommandResult::ListRecentCompleted(PluginResult::Ok(downloads))
                if downloads.len() == 2
        ));
        let own = DownloadClientFunctions {
            list_recent_completed: Some(recent),
            ..functions()
        };
        assert!(matches!(
            bridge_download_client_command(&own, command()),
            PluginDownloadClientCommandResult::ListRecentCompleted(PluginResult::Ok(downloads))
                if downloads.len() == 1 && downloads[0].client_item_id == "recent"
        ));
    }

    #[test]
    fn exact_lookup_returns_only_the_requested_completed_download() {
        let functions = DownloadClientFunctions {
            list_completed: two_completed,
            ..functions()
        };
        let lookup = |client_item_id: &str| {
            let answer = bridge_download_client_command(
                &functions,
                PluginDownloadClientCommand::GetCompleted(PluginDownloadGetCompletedRequest {
                    client_item_id: client_item_id.to_string(),
                }),
            );
            let PluginDownloadClientCommandResult::GetCompleted(PluginResult::Ok(found)) = answer
            else {
                panic!("expected a lookup result");
            };
            found.map(|download| download.client_item_id)
        };
        assert_eq!(lookup("second").as_deref(), Some("second"));
        assert_eq!(lookup("third"), None);
    }

    /// The payload the client is handed is the one that was decoded.
    #[test]
    fn an_add_request_reaches_the_client_without_a_copy() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEEN: AtomicUsize = AtomicUsize::new(0);

        fn add(
            request: PluginDownloadClientAddRequest,
        ) -> PluginResult<PluginDownloadClientAddResponse> {
            let payload = request.source.torrent_bytes_base64.expect("a payload");
            SEEN.store(payload.as_ptr() as usize, Ordering::SeqCst);
            scope_unsupported()
        }
        let request: PluginDownloadClientAddRequest = crate::json::from_str(
            r#"{"source":{"kind":"torrent_bytes","torrent_bytes_base64":"ZDQ6aW5mb2Vl"},"release":{"release_title":"Example"},"title":{"title_name":"Example","media_facet":"tv"},"routing":{}}"#,
        )
        .unwrap();
        let payload = request
            .source
            .torrent_bytes_base64
            .as_ref()
            .unwrap()
            .as_ptr() as usize;
        let functions = DownloadClientFunctions { add, ..functions() };
        bridge_download_client_command(&functions, PluginDownloadClientCommand::Add(request));
        assert_eq!(SEEN.load(Ordering::SeqCst), payload);
    }
}
