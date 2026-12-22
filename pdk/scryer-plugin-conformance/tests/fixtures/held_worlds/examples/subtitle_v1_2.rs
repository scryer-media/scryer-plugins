use held_worlds_fixture::{descriptor, unsupported};
use scryer_plugin_pdk::sdk::{
    self, PluginResult,
    command::{PluginSubtitleCommand as Command, PluginSubtitleCommandResult as Answer},
};

wit_bindgen::generate!({
    world: "scryer:subtitle/subtitle-provider@1.2.0",
    path: [
        "../../../../scryer-plugin-pdk/wit/host-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/runtime-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/payload-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/subtitle-v1.2.0",
    ],
    generate_all,
});

fn describe() -> sdk::PluginDescriptor {
    descriptor(
        "held-subtitle",
        sdk::ProviderDescriptor::Subtitle(sdk::SubtitleDescriptor {
            provider_type: "held-subtitle".to_string(),
            provider_aliases: Vec::new(),
            config_fields: Vec::new(),
            default_base_url: None,
            allowed_hosts: Vec::new(),
            capabilities: sdk::SubtitleCapabilities::default(),
        }),
    )
}

async fn handle(command: Command) -> Answer {
    let refused = unsupported();
    match command {
        Command::ValidateConfig(_) => Answer::ValidateConfig(PluginResult::Err(refused)),
        Command::Search(_) => Answer::Search(PluginResult::Err(refused)),
        Command::Download(_) => Answer::Download(PluginResult::Err(refused)),
        Command::Generate(_) => Answer::Generate(PluginResult::Err(refused)),
        Command::Sync(_) => Answer::Sync(PluginResult::Err(refused)),
    }
}

scryer_plugin_pdk::__scryer_subtitle_v1_2_component_main!(descriptor = describe, handler = handle,);
