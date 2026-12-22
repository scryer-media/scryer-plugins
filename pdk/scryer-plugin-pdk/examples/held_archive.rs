//! An archive 1.2 component that never touches a payload. `tests/held_imports.rs`
//! checks that it imports the payload interface all the same.

use scryer_plugin_pdk::sdk;

wit_bindgen::generate!({
    world: "scryer:archive/archive-extractor@1.2.0",
    path: [
        "wit/payload-v1.0.0",
        "wit/archive-v1.1.0",
        "wit/archive-v1.2.0",
    ],
    generate_all,
});

fn descriptor() -> sdk::PluginDescriptor {
    unreachable!("the fixture is never invoked")
}

fn handle(command: sdk::ArchivePluginProcessRequest) -> sdk::ArchivePluginProcessResponse {
    unreachable!("the fixture is never invoked with {command:?}")
}

scryer_plugin_pdk::__scryer_archive_v1_2_component_main!(descriptor = descriptor, handler = handle,);
