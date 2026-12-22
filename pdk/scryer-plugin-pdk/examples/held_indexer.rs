//! An indexer 1.2 component that never touches a payload. `tests/held_imports.rs`
//! checks that it imports the payload interface all the same.

use scryer_plugin_pdk::{Error, sdk};

fn descriptor() -> sdk::PluginDescriptor {
    unreachable!("the fixture is never invoked")
}

async fn search(_request: sdk::PluginSearchRequest) -> Result<sdk::PluginSearchResponse, Error> {
    Ok(sdk::PluginSearchResponse::default())
}

scryer_plugin_pdk::__scryer_indexer_v1_2_component_main!(descriptor = descriptor, search = search);
