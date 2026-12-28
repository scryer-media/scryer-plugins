//! The example indexer of `src/lib.rs`, with a search handler that pushes its
//! rows and strategies that run at the same time.

use scryer_plugin_pdk::Error;
use scryer_plugin_pdk::component::{RowSink, sleep};
use scryer_plugin_pdk::sdk::*;

#[path = "../src/rows.rs"]
mod rows;

use rows::*;

fn descriptor() -> PluginDescriptor {
    rows::descriptor(4)
}

async fn search(
    request: PluginSearchRequest,
    rows: &mut RowSink,
) -> Result<PluginSearchResponse, Error> {
    match request.query.as_str() {
        "nothing" => {}
        "every-field" => {
            rows.push(every_field()).await?;
            rows.push(bare()).await?;
            return Ok(PluginSearchResponse {
                api_current: Some(1),
                next_cursor: Some("next".into()),
                ..PluginSearchResponse::default()
            });
        }
        "many" => {
            for _ in 0..MANY {
                rows.push(bare()).await?;
            }
        }
        // Goes on after the host stopped listening.
        "many-regardless" => {
            for _ in 0..MANY {
                let _ = rows.push(bare()).await;
            }
        }
        "releases" => {
            for number in 0..request.limit {
                rows.push(release(number)).await?;
            }
        }
        // Lets the other strategies run between its rows.
        "paged" => {
            for number in 0..3 {
                rows.push(release(number)).await?;
                sleep(1).await;
            }
        }
        "partial" => {
            rows.push(bare()).await?;
            return Err(partial(PluginSearchResponse::default()));
        }
        "pushed-and-returned" => {
            rows.push(every_field()).await?;
            return Ok(PluginSearchResponse {
                results: vec![bare()],
                ..PluginSearchResponse::default()
            });
        }
        _ => return Err(no_answer()),
    }
    Ok(PluginSearchResponse::default())
}

scryer_plugin_pdk::scryer_indexer_v1_3_component_main!(
    descriptor = descriptor,
    search_rows = search,
);
