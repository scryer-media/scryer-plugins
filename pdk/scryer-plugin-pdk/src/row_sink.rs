//! Where a search handler puts its rows, one at a time.
//!
//! [`RowSink`] names no contract: what a row becomes is behind [`RowStream`],
//! which [`component_v1_3`](crate::component_v1_3) implements. Shared crates can
//! therefore push rows and still be linked into components of other worlds.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use scryer_plugin_sdk::{
    IndexerSearchPluginError, PluginErrorDetails, PluginSearchResponse, PluginSearchResult,
};

use crate::error::{StructuredPluginError, structured_plugin_error};

/// Why a [`RowSink`] takes no more rows.
///
/// Return it from the handler, with `?` or inside an error of your own. The
/// invocation ends the way the variant says whatever the handler returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowSinkError {
    /// The host stopped listening. The invocation ends as cancelled.
    HostStopped,
    /// A row has a `provider_extra` value that cannot be written. The
    /// invocation ends as failed.
    UnwritableRow,
}

impl fmt::Display for RowSinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::HostStopped => "the host stopped reading search rows",
            Self::UnwritableRow => "a search row cannot be written",
        })
    }
}

impl std::error::Error for RowSinkError {}

pub(crate) type RowFuture<'a> = Pin<Box<dyn Future<Output = Result<(), RowSinkError>> + 'a>>;

/// The rows of one reply or strategy event on their way to the host.
#[cfg_attr(not(feature = "payload"), expect(dead_code))]
pub(crate) trait RowStream {
    fn write(&mut self, row: PluginSearchResult) -> RowFuture<'_>;

    /// Completes when every row is with the host and the stream is closed.
    fn finish(&mut self) -> RowFuture<'_>;
}

enum Rows {
    Collected(Vec<PluginSearchResult>),
    #[cfg_attr(not(feature = "payload"), expect(dead_code))]
    Streamed(Box<dyn RowStream>),
}

/// Takes the rows of one search, in order.
///
/// Push a row as soon as it is made: once [`push`](Self::push) returns, the
/// plugin no longer holds it. The exception is a search plan whose strategies
/// run at the same time. The rows of one strategy at a time go to the host, and
/// another strategy's stay here until that one is done, so a push never waits
/// for another strategy.
pub struct RowSink {
    rows: Rows,
    pushed: usize,
    ended: Option<RowSinkError>,
}

impl RowSink {
    /// A sink that keeps its rows, for [`into_collected`](Self::into_collected).
    pub fn collecting() -> Self {
        Self::new(Rows::Collected(Vec::new()))
    }

    #[cfg(feature = "payload")]
    pub(crate) fn streaming(stream: impl RowStream + 'static) -> Self {
        Self::new(Rows::Streamed(Box::new(stream)))
    }

    fn new(rows: Rows) -> Self {
        Self {
            rows,
            pushed: 0,
            ended: None,
        }
    }

    /// Hands one row over. After an error every further push returns the same
    /// one.
    pub async fn push(&mut self, row: PluginSearchResult) -> Result<(), RowSinkError> {
        if let Some(ended) = self.ended {
            return Err(ended);
        }
        match &mut self.rows {
            Rows::Collected(rows) => rows.push(row),
            Rows::Streamed(stream) => {
                if let Err(ended) = stream.write(row).await {
                    self.ended = Some(ended);
                    return Err(ended);
                }
            }
        }
        self.pushed += 1;
        Ok(())
    }

    /// How many rows were pushed.
    pub fn pushed(&self) -> usize {
        self.pushed
    }

    /// The rows of a [`collecting`](Self::collecting) sink. None for the sink a
    /// handler is given, whose rows are gone.
    pub fn into_collected(self) -> Vec<PluginSearchResult> {
        match self.rows {
            Rows::Collected(rows) => rows,
            Rows::Streamed(_) => Vec::new(),
        }
    }

    /// Closes the stream, or tells why it ended early.
    #[cfg(feature = "payload")]
    pub(crate) async fn finish(&mut self) -> Result<(), RowSinkError> {
        if let Some(ended) = self.ended {
            return Err(ended);
        }
        match &mut self.rows {
            Rows::Collected(_) => Ok(()),
            Rows::Streamed(stream) => stream.finish().await,
        }
    }
}

/// Runs a handler that pushes its rows and puts them back where a handler that
/// returns its rows has them: in the response, or in the partial results of the
/// error. Rows ahead of any other error are dropped.
///
/// For tests, and for a component whose world has no row stream.
pub async fn collect_rows<H>(handler: H) -> Result<PluginSearchResponse, crate::Error>
where
    H: AsyncFnOnce(&mut RowSink) -> Result<PluginSearchResponse, crate::Error>,
{
    let mut sink = RowSink::collecting();
    let result = handler(&mut sink).await;
    let rows = sink.into_collected();
    match result {
        Ok(mut response) => {
            put_ahead(&mut response, rows);
            Ok(response)
        }
        Err(error) => Err(with_partial_rows(error, rows)),
    }
}

fn put_ahead(response: &mut PluginSearchResponse, mut rows: Vec<PluginSearchResult>) {
    rows.append(&mut response.results);
    response.results = rows;
}

fn with_partial_rows(error: crate::Error, rows: Vec<PluginSearchResult>) -> crate::Error {
    let Some(structured) = error.downcast_ref::<StructuredPluginError>() else {
        return error;
    };
    let mut plugin_error = structured.plugin_error().clone();
    let Some(PluginErrorDetails::IndexerSearch(IndexerSearchPluginError::PartialResults {
        response,
        ..
    })) = &mut plugin_error.details
    else {
        return error;
    };
    put_ahead(response, rows);
    structured_plugin_error(plugin_error)
}
