use held_worlds_fixture::{descriptor, unsupported};
use scryer_plugin_pdk::sdk::{
    self, PluginResult,
    command::{PluginListCommand as Command, PluginListCommandResult as Answer},
};

wit_bindgen::generate!({
    world: "scryer:lists/list-provider@1.1.0",
    path: [
        "../../../../scryer-plugin-pdk/wit/host-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/runtime-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/payload-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/list-v1.1.0",
    ],
    generate_all,
});

fn describe() -> sdk::PluginDescriptor {
    descriptor(
        "held-list",
        sdk::ProviderDescriptor::ListProvider(sdk::ListProviderDescriptor {
            provider_type: "held-list".to_string(),
            provider_aliases: Vec::new(),
            config_fields: Vec::new(),
            summary: None,
            blurb: None,
            tile: None,
            brand_url_template: None,
            coverage: Vec::new(),
            auth: sdk::ListProviderAuth::default(),
            member_key: None,
            groups: Vec::new(),
            notes: Vec::new(),
            url_patterns: Vec::new(),
            capabilities: sdk::ListProviderCapabilities::default(),
            default_base_url: None,
            allowed_hosts: Vec::new(),
            rate_limit_seconds: None,
        }),
    )
}

async fn handle(command: Command) -> Answer {
    let refused = unsupported();
    match command {
        Command::Fetch(_) => Answer::Fetch(PluginResult::Err(refused)),
        Command::Account(_) => Answer::Account(PluginResult::Err(refused)),
        Command::Health(_) => Answer::Health(PluginResult::Err(refused)),
    }
}

scryer_plugin_pdk::__scryer_list_v1_1_component_main!(descriptor = describe, handler = handle,);
