use held_worlds_fixture::{descriptor, unsupported};
use scryer_plugin_pdk::payload::{BodyPart, PayloadError, PayloadHost, install_payload_host};
use scryer_plugin_pdk::sdk::{
    self, PluginResult,
    command::{
        PluginDownloadClientCommand as Command, PluginDownloadClientCommandResult as Answer,
    },
};
use scryer_plugin_pdk::{PluginHttpRequest, PluginHttpResponse};

wit_bindgen::generate!({
    world: "scryer:download-client/download-client@1.1.0",
    path: [
        "../../../../scryer-plugin-pdk/wit/host-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/runtime-v1.0.0",
        "../../../../scryer-plugin-pdk/wit/download-client-v1.1.0",
    ],
    generate_all,
    async: false,
});

use self::scryer::download_client::payload;

fn describe() -> sdk::PluginDescriptor {
    descriptor(
        "held-download-client",
        sdk::ProviderDescriptor::DownloadClient(sdk::DownloadClientDescriptor {
            provider_type: "held-download-client".to_string(),
            provider_aliases: Vec::new(),
            config_fields: Vec::new(),
            default_base_url: None,
            allowed_hosts: Vec::new(),
            accepted_inputs: Vec::new(),
            isolation_modes: Vec::new(),
            capabilities: sdk::DownloadClientCapabilities::default(),
        }),
    )
}

/// Sends the file of an add on its own, which the tests' hosts never have.
fn http(
    request: &PluginHttpRequest,
    _parts: &[BodyPart],
) -> Result<PluginHttpResponse, PayloadError> {
    let head = payload::HttpHead {
        method: "POST".to_string(),
        url: request.url.clone(),
        headers: Vec::new(),
    };
    match payload::http(&head, &[payload::Part::Payload]) {
        Ok(response) => Ok(PluginHttpResponse {
            status: response.status,
            headers: Default::default(),
            body: response.body,
        }),
        Err(_) => Err(PayloadError::NoPayload),
    }
}

fn handle(command: Command) -> Answer {
    install_payload_host(PayloadHost {
        info: || payload::info().map(|info| info.length),
        read: payload::read,
        http,
    });
    match command {
        Command::ListQueue => Answer::ListQueue(PluginResult::Err(unsupported())),
        _ => Answer::TestConnection(PluginResult::Err(unsupported())),
    }
}

scryer_plugin_pdk::__scryer_family_component_main!(
    component = HeldDownloadClient,
    transport = host_call,
    dispatch = scryer_plugin_pdk::family::dispatch_download_client,
    descriptor = describe,
    handler = handle,
);
