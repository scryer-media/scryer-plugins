//! An indexer 1.1 component that calls code written for both contracts.
//! `tests/held_imports.rs` checks that it does not import the payload
//! interface, which its host would refuse.

use scryer_plugin_pdk::held::{self, HeldBody};
use scryer_plugin_pdk::{Error, HttpRequest, sdk};

fn descriptor() -> sdk::PluginDescriptor {
    unreachable!("the fixture is never invoked")
}

async fn search(request: sdk::PluginSearchRequest) -> Result<sdk::PluginSearchResponse, Error> {
    if held::available() {
        let response = held::http(&HttpRequest::new(request.query), HeldBody::new(), None).await?;
        drop(response.body.read(0, 16)?);
    }
    Ok(sdk::PluginSearchResponse::default())
}

scryer_plugin_pdk::scryer_indexer_component_main!(descriptor = descriptor, search = search);
