//! An archive 1.2 component that reads its input through `std`.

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

/// Answers with the size of the archive, which it reads whole.
fn handle(request: sdk::ArchivePluginProcessRequest) -> sdk::ArchivePluginProcessResponse {
    let read = match request.operation {
        sdk::ArchivePluginOperation::ExtractArchive { archive_path, .. } => {
            std::fs::read(archive_path).ok()
        }
        _ => None,
    };
    sdk::ArchivePluginProcessResponse {
        status: match read {
            Some(_) => sdk::ArchivePluginStatus::Ok,
            None => sdk::ArchivePluginStatus::Failed,
        },
        replaced_source_paths: Vec::new(),
        processed_recovery_paths: Vec::new(),
        files: Vec::new(),
        expanded_bytes: read.map(|bytes| bytes.len() as u64),
        copied_bytes: None,
        staged_bytes: None,
        error_code: None,
        message: None,
    }
}

scryer_plugin_pdk::__scryer_archive_v1_2_component_main!(descriptor = describe, handler = handle,);
