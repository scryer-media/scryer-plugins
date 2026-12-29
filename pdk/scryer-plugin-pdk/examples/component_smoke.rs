//! Compile-only guard for the indexer entry macro with an action handler.

use scryer_plugin_pdk::component::ActionReply;
use scryer_plugin_pdk::sdk::command::PluginActionRequest;
use scryer_plugin_pdk::{Error, sdk};

fn descriptor() -> sdk::PluginDescriptor {
    unreachable!("component smoke fixture is never invoked")
}

async fn search(_request: sdk::PluginSearchRequest) -> Result<sdk::PluginSearchResponse, Error> {
    Ok(sdk::PluginSearchResponse::default())
}

async fn action(request: PluginActionRequest) -> Result<ActionReply, Error> {
    unreachable!("component smoke fixture is never invoked with {request:?}")
}

scryer_plugin_pdk::__scryer_indexer_v1_2_component_main!(
    descriptor = descriptor,
    search = search,
    action = action,
);
