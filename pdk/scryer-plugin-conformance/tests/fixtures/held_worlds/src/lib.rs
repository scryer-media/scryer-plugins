//! What the example components share: a descriptor per family and the answer
//! they give to every command. The tests of this repository build them to check
//! that a component of each contract links, describes itself and answers.

use scryer_plugin_pdk::sdk::{
    PluginDescriptor, PluginError, PluginErrorCode, ProviderDescriptor, SDK_VERSION,
    current_sdk_constraint,
};

pub fn descriptor(id: &str, provider: ProviderDescriptor) -> PluginDescriptor {
    PluginDescriptor {
        id: id.to_string(),
        name: id.to_string(),
        version: "1.0.0".to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: Vec::new(),
        settings: Vec::new(),
        provider,
    }
}

pub fn unsupported() -> PluginError {
    PluginError {
        code: PluginErrorCode::Unsupported,
        public_message: "This component answers no command.".to_string(),
        debug_message: None,
        retry_after_seconds: None,
        details: None,
    }
}
