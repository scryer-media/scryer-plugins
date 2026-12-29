//! The engine with the releases of a search back in its response.

use super::*;

/// Drive one engine future to completion. Every mock boundary resolves
/// immediately, so a bare poll loop is enough and keeps the crate free of an
/// async runtime it would never ship.
pub(super) fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
}

pub(super) async fn search_with_host<H: EngineHost>(
    host: &mut H,
    definition: Definition,
    request: PluginSearchRequest,
    config: BTreeMap<String, String>,
) -> Result<PluginSearchResponse, EngineError> {
    let mut rows = RowSink::collecting();
    let response = super::search_with_host(host, definition, request, config, &mut rows).await?;
    assert!(response.results.is_empty());
    Ok(PluginSearchResponse {
        results: rows.into_collected(),
        ..response
    })
}

/// [`super::resume`], with a search page read. A search that completes has the
/// releases of its last page.
pub(super) fn resume(continuation: Suspended, input: ResumeInput) -> Result<Step, EngineError> {
    let mut rows = RowSink::collecting();
    let mut step = resume_into(continuation, input, &mut rows)?;
    if let Step::SearchComplete { response } = &mut step {
        response.results = rows.into_collected();
    }
    Ok(step)
}

pub(super) fn resume_into(
    continuation: Suspended,
    input: ResumeInput,
    rows: &mut RowSink,
) -> Result<Step, EngineError> {
    match super::resume(continuation, input)? {
        Step::SearchPage { page } => block_on(read_search_page(*page, rows)),
        step => Ok(step),
    }
}

fn collect(
    read: impl AsyncFnOnce(&mut RowSink) -> Result<(), PageError>,
) -> Result<Vec<PluginSearchResult>, String> {
    let mut rows = RowSink::collecting();
    match block_on(read(&mut rows)) {
        Ok(()) => Ok(rows.into_collected()),
        Err(PageError::Unreadable(error)) => Err(error),
        Err(PageError::RowsEnded(ended)) => panic!("a collecting sink ended: {ended}"),
    }
}

pub(super) fn parse_search_response(
    definition: &Definition,
    path: &SearchPath,
    response: &PluginHttpResponse,
    variables: &mut Variables,
) -> Result<Vec<PluginSearchResult>, String> {
    collect(async |rows| {
        read_search_body(
            definition,
            path,
            response.body.clone(),
            None,
            variables,
            rows,
        )
        .await
    })
}

pub(super) fn parse_json_results(
    definition: &Definition,
    body: &str,
    variables: &mut Variables,
) -> Result<Vec<PluginSearchResult>, String> {
    collect(async |rows| read_json_rows(definition, body, variables, rows).await)
}
