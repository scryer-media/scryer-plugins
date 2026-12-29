//! An archive 1.3 component that reads its input and writes its output through
//! `std`, in a handler that is not asynchronous.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use held_worlds_fixture::descriptor;
use scryer_plugin_pdk::sdk;

wit_bindgen::generate!({
    world: "scryer:archive/archive-extractor@1.3.0",
    path: [
        "../../../../scryer-plugin-pdk/wit/payload-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/archive-v1.1.0",
        "../../../../scryer-plugin-pdk/wit/archive-v1.3.0",
    ],
    generate_all,
});

/// The one file the component writes.
const OUTPUT: &str = "upper.txt";

fn describe() -> sdk::PluginDescriptor {
    descriptor(
        "async-archive",
        sdk::ProviderDescriptor::ArchiveExtractor(sdk::ArchiveExtractorDescriptor {
            provider_type: "async-archive".to_string(),
            provider_aliases: Vec::new(),
            config_fields: Vec::new(),
            default_base_url: None,
            allowed_hosts: Vec::new(),
            capabilities: sdk::ArchiveExtractorCapabilities::default(),
        }),
    )
}

/// Copies `source` to `output` in upper case, a piece at a time, and returns
/// the number of bytes.
fn upper_case(source: &Path, output: &Path) -> io::Result<u64> {
    let mut source = File::open(source)?;
    let mut output = File::create(output)?;
    let mut piece = vec![0; 8 * 1024];
    let mut written = 0;
    loop {
        let read = source.read(&mut piece)?;
        if read == 0 {
            break;
        }
        piece[..read].make_ascii_uppercase();
        output.write_all(&piece[..read])?;
        written += read as u64;
    }
    output.flush()?;
    Ok(written)
}

fn response(
    status: sdk::ArchivePluginStatus,
    message: Option<String>,
) -> sdk::ArchivePluginProcessResponse {
    sdk::ArchivePluginProcessResponse {
        status,
        replaced_source_paths: Vec::new(),
        processed_recovery_paths: Vec::new(),
        files: Vec::new(),
        expanded_bytes: None,
        copied_bytes: None,
        staged_bytes: None,
        error_code: None,
        message,
    }
}

fn handle(request: sdk::ArchivePluginProcessRequest) -> sdk::ArchivePluginProcessResponse {
    let sdk::ArchivePluginOperation::ExtractArchive {
        archive_path,
        output_dir,
        ..
    } = request.operation
    else {
        return response(sdk::ArchivePluginStatus::UnsupportedFormat, None);
    };
    match upper_case(
        Path::new(&archive_path),
        &Path::new(&output_dir).join(OUTPUT),
    ) {
        Ok(size) => sdk::ArchivePluginProcessResponse {
            files: vec![sdk::ArchivePluginExtractedFile {
                relative_path: OUTPUT.to_string(),
                size: Some(size),
                checksum: None,
            }],
            expanded_bytes: Some(size),
            ..response(sdk::ArchivePluginStatus::Ok, None)
        },
        Err(error) => response(
            sdk::ArchivePluginStatus::Failed,
            Some(error.kind().to_string()),
        ),
    }
}

scryer_plugin_pdk::__scryer_archive_v1_3_component_main!(descriptor = describe, handler = handle,);
