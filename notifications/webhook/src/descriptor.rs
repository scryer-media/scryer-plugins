//! What the channel tells the host about itself.

use scryer_plugin_sdk::{
    ConditionOp, ConfigFieldDef, ConfigFieldOption, ConfigFieldType, FieldCondition,
    NotificationCapabilities, NotificationDeliveryMode, NotificationDescriptor,
    NotificationEventType, NotificationPayloadFormat, PluginDescriptor, ProviderDescriptor,
    SDK_VERSION, current_sdk_constraint,
};

use crate::PROVIDER_TYPE;
use crate::config::{AuthType, Choice, ContentType, Method, Setting};

pub fn build_descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: "webhook".to_string(),
        name: "Webhook".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: Vec::new(),
        provider: ProviderDescriptor::Notification(NotificationDescriptor {
            provider_type: PROVIDER_TYPE.to_string(),
            provider_aliases: vec![],
            default_base_url: None,
            allowed_hosts: vec![],
            capabilities: NotificationCapabilities {
                supports_test: true,
                delivery_modes: vec![NotificationDeliveryMode::Webhook],
                payload_formats: vec![
                    NotificationPayloadFormat::StructuredJson,
                    NotificationPayloadFormat::PlainText,
                ],
                supported_events: supported_events(),
                ..NotificationCapabilities::default()
            },
            config_fields: config_fields(),
        }),
    }
}

fn config_fields() -> Vec<ConfigFieldDef> {
    vec![
        ConfigFieldDef {
            required: true,
            ..field(
                Setting::WebhookUrl,
                "Webhook URL",
                ConfigFieldType::String,
                "The http or https URL to send notifications to. Put credentials in the authentication settings, not in the URL.",
            )
        },
        select::<Method>(Setting::Method, "HTTP Method", None),
        select::<ContentType>(
            Setting::ContentType,
            "Content Type",
            Some("The format of the request body."),
        ),
        select::<AuthType>(
            Setting::AuthType,
            "Authentication",
            Some("How requests prove who they come from."),
        ),
        auth_field(
            Setting::AuthUsername,
            "Username",
            ConfigFieldType::String,
            "Used with Basic authentication.",
            AuthType::Basic,
            true,
        ),
        auth_field(
            Setting::AuthPassword,
            "Password",
            ConfigFieldType::Password,
            "Used with Basic authentication.",
            AuthType::Basic,
            false,
        ),
        auth_field(
            Setting::AuthToken,
            "Bearer Token",
            ConfigFieldType::Password,
            "Used with Bearer token authentication. The token alone, without the word Bearer.",
            AuthType::Bearer,
            true,
        ),
        auth_field(
            Setting::AuthHeaderName,
            "Secret Header Name",
            ConfigFieldType::String,
            "Used with Secret header authentication, for example X-Api-Key.",
            AuthType::Header,
            true,
        ),
        auth_field(
            Setting::AuthHeaderValue,
            "Secret Header Value",
            ConfigFieldType::Password,
            "Used with Secret header authentication.",
            AuthType::Header,
            true,
        ),
        field(
            Setting::SigningSecret,
            "Signing Secret",
            ConfigFieldType::Password,
            "Signs every request so the receiver can check it came from Scryer. Any text, or a whsec_ secret from the receiver. Leave empty to send unsigned requests.",
        ),
        advanced(field(
            Setting::CustomHeaders,
            "Custom Headers",
            ConfigFieldType::Multiline,
            "One Header-Name: value per line. The values are not stored as secrets; use the authentication settings for a secret.",
        )),
        advanced(field(
            Setting::BodyTemplate,
            "Body Template",
            ConfigFieldType::Multiline,
            "Replaces the standard body. Text with {{placeholders}} such as {{summary_title}}; for a form body, one name=value per line. The plugin's documentation lists the placeholders.",
        )),
        advanced(field(
            Setting::AcceptedStatuses,
            "Accepted Status Codes",
            ConfigFieldType::String,
            "The status codes that count as delivered, separated by commas. Leave empty to accept any 2xx.",
        )),
    ]
}

fn field(
    setting: Setting,
    label: &str,
    field_type: ConfigFieldType,
    help_text: &str,
) -> ConfigFieldDef {
    ConfigFieldDef {
        key: setting.key().to_string(),
        label: label.to_string(),
        field_type,
        help_text: Some(help_text.to_string()),
        ..Default::default()
    }
}

fn advanced(field: ConfigFieldDef) -> ConfigFieldDef {
    ConfigFieldDef {
        advanced: true,
        ..field
    }
}

fn select<C: Choice>(setting: Setting, label: &str, help_text: Option<&str>) -> ConfigFieldDef {
    ConfigFieldDef {
        key: setting.key().to_string(),
        label: label.to_string(),
        field_type: ConfigFieldType::Select,
        default_value: Some(C::default().value().to_string()),
        options: C::ALL
            .iter()
            .map(|choice| ConfigFieldOption {
                value: choice.value().to_string(),
                label: choice.label().to_string(),
                config_overrides: Default::default(),
            })
            .collect(),
        help_text: help_text.map(str::to_string),
        ..Default::default()
    }
}

/// A field one kind of authentication uses.
fn auth_field(
    setting: Setting,
    label: &str,
    field_type: ConfigFieldType,
    help_text: &str,
    auth_type: AuthType,
    needed: bool,
) -> ConfigFieldDef {
    let chosen = FieldCondition {
        key: Setting::AuthType.key().to_string(),
        op: ConditionOp::Eq,
        values: vec![auth_type.value().to_string()],
    };
    ConfigFieldDef {
        required_when: needed.then(|| chosen.clone()),
        visible_when: Some(chosen),
        ..field(setting, label, field_type, help_text)
    }
}

/// Every event the host sends. Which of them a channel receives is chosen in
/// Scryer.
fn supported_events() -> Vec<NotificationEventType> {
    vec![
        NotificationEventType::Grab,
        NotificationEventType::Download,
        NotificationEventType::Upgrade,
        NotificationEventType::ImportComplete,
        NotificationEventType::ImportRejected,
        NotificationEventType::Rename,
        NotificationEventType::TitleAdded,
        NotificationEventType::TitleDeleted,
        NotificationEventType::TitleMoved,
        NotificationEventType::FileDeleted,
        NotificationEventType::FileDeletedForUpgrade,
        NotificationEventType::FileRestored,
        NotificationEventType::PostProcessingCompleted,
        NotificationEventType::SubtitleDownloaded,
        NotificationEventType::SubtitleSearchFailed,
        NotificationEventType::MediaRequestSubmitted,
        NotificationEventType::MediaRequestApproved,
        NotificationEventType::MediaRequestRejected,
        NotificationEventType::MediaRequestCanceled,
        NotificationEventType::HealthIssue,
        NotificationEventType::HealthRestored,
        NotificationEventType::ListTitleAdded,
        NotificationEventType::ListRequestSubmitted,
        NotificationEventType::ListItemHeld,
        NotificationEventType::ListTitleLeft,
        NotificationEventType::ListSyncFailed,
        NotificationEventType::ListUnfollowed,
        NotificationEventType::LifecycleRuleNotified,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notification() -> NotificationDescriptor {
        match build_descriptor().provider {
            ProviderDescriptor::Notification(notification) => notification,
            provider => panic!("expected notification provider, got {provider:?}"),
        }
    }

    #[test]
    fn the_settings_keep_their_keys_types_and_defaults() {
        let fields = notification().config_fields;
        let shape: Vec<_> = fields
            .iter()
            .map(|field| {
                (
                    field.key.as_str(),
                    field.field_type,
                    field.required,
                    field.default_value.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("webhook_url", ConfigFieldType::String, true, None),
                ("method", ConfigFieldType::Select, false, Some("POST")),
                (
                    "content_type",
                    ConfigFieldType::Select,
                    false,
                    Some("application/json")
                ),
                ("auth_type", ConfigFieldType::Select, false, Some("none")),
                ("auth_username", ConfigFieldType::String, false, None),
                ("auth_password", ConfigFieldType::Password, false, None),
                ("auth_token", ConfigFieldType::Password, false, None),
                ("auth_header_name", ConfigFieldType::String, false, None),
                ("auth_header_value", ConfigFieldType::Password, false, None),
                ("signing_secret", ConfigFieldType::Password, false, None),
                ("custom_headers", ConfigFieldType::Multiline, false, None),
                ("body_template", ConfigFieldType::Multiline, false, None),
                ("accepted_statuses", ConfigFieldType::String, false, None),
            ]
        );
        let options: Vec<_> = fields
            .iter()
            .flat_map(|field| &field.options)
            .map(|option| option.value.as_str())
            .collect();
        assert_eq!(
            options,
            [
                "POST",
                "PUT",
                "PATCH",
                "application/json",
                "application/x-www-form-urlencoded",
                "text/plain",
                "none",
                "basic",
                "bearer",
                "header",
            ]
        );
    }

    #[test]
    fn a_field_of_one_authentication_depends_on_the_choice() {
        for field in notification().config_fields {
            let condition = |value: &str| {
                Some(FieldCondition {
                    key: "auth_type".to_string(),
                    op: ConditionOp::Eq,
                    values: vec![value.to_string()],
                })
            };
            let (visible, required) = match field.key.as_str() {
                "auth_username" => (condition("basic"), condition("basic")),
                "auth_password" => (condition("basic"), None),
                "auth_token" => (condition("bearer"), condition("bearer")),
                "auth_header_name" | "auth_header_value" => {
                    (condition("header"), condition("header"))
                }
                _ => (None, None),
            };
            assert_eq!(field.visible_when, visible, "{}", field.key);
            assert_eq!(field.required_when, required, "{}", field.key);
        }
    }

    #[test]
    fn every_event_is_offered_once() {
        let events = notification().capabilities.supported_events;
        assert_eq!(events.len(), 28);
        for (index, event) in events.iter().enumerate() {
            assert!(!events[..index].contains(event), "{event:?}");
        }
        for event in [
            NotificationEventType::TitleMoved,
            NotificationEventType::MediaRequestCanceled,
            NotificationEventType::HealthIssue,
            NotificationEventType::ListSyncFailed,
        ] {
            assert!(events.contains(&event), "{event:?}");
        }
    }
}
