use held_worlds_fixture::{descriptor, unsupported};
use scryer_plugin_pdk::sdk::{
    self, PluginResult,
    command::{PluginNotificationCommand as Command, PluginNotificationCommandResult as Answer},
};

wit_bindgen::generate!({
    world: "scryer:notification/notification@1.1.0",
    path: [
        "../../../../scryer-plugin-pdk/wit/host-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/payload-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/notification-v1.1.0",
    ],
    generate_all,
});

fn describe() -> sdk::PluginDescriptor {
    descriptor(
        "held-notification",
        sdk::ProviderDescriptor::Notification(sdk::NotificationDescriptor {
            provider_type: "held-notification".to_string(),
            provider_aliases: Vec::new(),
            config_fields: Vec::new(),
            default_base_url: None,
            allowed_hosts: Vec::new(),
            capabilities: sdk::NotificationCapabilities::default(),
        }),
    )
}

async fn handle(command: Command) -> Answer {
    let refused = unsupported();
    match command {
        Command::Send(_) => Answer::Send(PluginResult::Err(refused)),
        Command::Action(_) => Answer::Action(PluginResult::Err(refused)),
    }
}

scryer_plugin_pdk::__scryer_notification_v1_1_component_main!(
    descriptor = describe,
    handler = handle,
);
