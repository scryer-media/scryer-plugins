//! A subtitle 1.1 component that calls code written for both contracts.
//! `tests/held_imports.rs` checks that it does not import the payload
//! interface, which its host would refuse.

use scryer_plugin_pdk::HttpRequest;
use scryer_plugin_pdk::held::{self, HeldBody};
use scryer_plugin_pdk::sdk;

wit_bindgen::generate!({
    world: "scryer:subtitle/subtitle-provider@1.1.0",
    path: [
        "wit/host-v1.0.0",
        "wit/runtime-v1.0.0",
        "wit/subtitle-v1.1.0",
    ],
    generate_all,
});

fn descriptor() -> sdk::PluginDescriptor {
    unreachable!("the fixture is never invoked")
}

async fn handle(
    command: sdk::command::PluginSubtitleCommand,
) -> sdk::command::PluginSubtitleCommandResult {
    if held::available() {
        let request = HttpRequest::new("https://subtitles.example/1.srt");
        let response = held::http(&request, HeldBody::new(), None)
            .await
            .expect("the fixture is never invoked");
        drop(response.body.read(0, 16));
    }
    unreachable!("the fixture is never invoked with {command:?}")
}

scryer_plugin_pdk::scryer_subtitle_component_main!(descriptor = descriptor, handler = handle);
