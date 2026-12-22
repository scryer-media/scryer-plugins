use held_worlds_fixture::descriptor;
use scryer_plugin_pdk::sdk;

wit_bindgen::generate!({
    world: "scryer:archive/archive-extractor@1.2.0",
    path: [
        "../../../../scryer-plugin-pdk/wit/payload-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/archive-v1.1.0",
        "../../../../scryer-plugin-pdk/wit/archive-v1.2.0",
    ],
    generate_all,
});

fn describe() -> sdk::PluginDescriptor {
    descriptor(
        "held-archive",
        sdk::ProviderDescriptor::ArchiveExtractor(sdk::ArchiveExtractorDescriptor {
            provider_type: "held-archive".to_string(),
            provider_aliases: Vec::new(),
            config_fields: Vec::new(),
            default_base_url: None,
            allowed_hosts: Vec::new(),
            capabilities: sdk::ArchiveExtractorCapabilities::default(),
        }),
    )
}

fn handle(command: sdk::ArchivePluginProcessRequest) -> sdk::ArchivePluginProcessResponse {
    unreachable!("the component is only described, never invoked with {command:?}")
}

scryer_plugin_pdk::__scryer_archive_v1_2_component_main!(descriptor = describe, handler = handle,);
