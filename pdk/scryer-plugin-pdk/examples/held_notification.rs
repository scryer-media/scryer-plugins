//! A notification 1.1 component that never touches a payload. `tests/held_imports.rs`
//! checks that it imports the payload interface all the same.

use scryer_plugin_pdk::sdk;

wit_bindgen::generate!({
    world: "scryer:notification/notification@1.1.0",
    path: [
        "wit/host-v1.0.0",
        "wit/payload-v1.0.0",
        "wit/notification-v1.1.0",
    ],
    generate_all,
});

fn descriptor() -> sdk::PluginDescriptor {
    unreachable!("the fixture is never invoked")
}

async fn handle(
    command: sdk::command::PluginNotificationCommand,
) -> sdk::command::PluginNotificationCommandResult {
    unreachable!("the fixture is never invoked with {command:?}")
}

scryer_plugin_pdk::__scryer_notification_v1_1_component_main!(
    descriptor = descriptor,
    handler = handle,
);
