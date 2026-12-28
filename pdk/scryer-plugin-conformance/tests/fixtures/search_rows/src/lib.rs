//! An indexer that answers from memory, by the query it is given. The tests of
//! this repository build it to check how a component of `scryer:indexer@1.3.0`
//! hands over its rows. `examples/search_row_sink.rs` is the same indexer with a
//! handler that pushes them.

use scryer_plugin_pdk::Error;
use scryer_plugin_pdk::component_v1_3::{results, wit_stream};
use scryer_plugin_pdk::sdk::*;

mod rows;

use rows::*;

fn descriptor() -> PluginDescriptor {
    rows::descriptor(1)
}

async fn search(request: PluginSearchRequest) -> Result<PluginSearchResponse, Error> {
    match request.query.as_str() {
        "nothing" => Ok(PluginSearchResponse::default()),
        "every-field" => Ok(PluginSearchResponse {
            results: vec![every_field(), bare()],
            api_current: Some(1),
            next_cursor: Some("next".into()),
            ..PluginSearchResponse::default()
        }),
        "many" => Ok(page(vec![bare(); MANY])),
        "releases" => Ok(page((0..request.limit).map(release).collect())),
        "partial" => Err(partial(page(vec![bare()]))),
        // Breaks the contract: the reply gets a stream of its own after this one.
        "second-stream" => {
            let (writer, reader) = wit_stream::new();
            results::accept_rows(None, reader);
            drop(writer);
            Ok(page(vec![bare()]))
        }
        _ => Err(no_answer()),
    }
}

fn page(results: Vec<PluginSearchResult>) -> PluginSearchResponse {
    PluginSearchResponse {
        results,
        ..PluginSearchResponse::default()
    }
}

scryer_plugin_pdk::scryer_indexer_v1_3_component_main!(descriptor = descriptor, search = search);
