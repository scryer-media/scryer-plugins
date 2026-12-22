//! A subtitle 1.2 component that never touches a payload. `tests/held_imports.rs`
//! checks that it imports the payload interface all the same.

use scryer_plugin_pdk::sdk;

wit_bindgen::generate!({
    world: "scryer:subtitle/subtitle-provider@1.2.0",
    path: [
        "wit/host-v1.0.0",
        "wit/runtime-v1.0.0",
        "wit/payload-v1.0.0",
        "wit/subtitle-v1.2.0",
    ],
    generate_all,
});

fn descriptor() -> sdk::PluginDescriptor {
    unreachable!("the fixture is never invoked")
}

async fn handle(
    command: sdk::command::PluginSubtitleCommand,
) -> sdk::command::PluginSubtitleCommandResult {
    unreachable!("the fixture is never invoked with {command:?}")
}

scryer_plugin_pdk::__scryer_subtitle_v1_2_component_main!(
    descriptor = descriptor,
    handler = handle,
);
