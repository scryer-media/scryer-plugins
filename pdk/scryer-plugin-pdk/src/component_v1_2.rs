//! Bindings of `scryer:indexer/indexer-plugin@1.2.0`, for
//! [`scryer_indexer_v1_2_component_main!`](crate::scryer_indexer_v1_2_component_main).
//!
//! The world is indexer 1.1 with held payloads. Everything a plugin calls stays
//! in [`component`](crate::component); a grab may also answer with
//! [`HeldGrabReply`](crate::component::HeldGrabReply).

use std::future::Future;

use scryer_plugin_sdk::command::PluginActionRequest;

use crate::component::{self, ActionReply};

pub use crate::component::{dispatch_search, dispatch_search_plan};

wit_bindgen::generate!({
    world: "scryer:pdk-held/held-indexer-plugin@1.0.0",
    path: [
        "wit/payload-v1.0.0",
        "wit/indexer-v1.1.0",
        "wit/indexer-v1.2.0",
        "wit/pdk-held-v1.0.0",
    ],
    with: {
        "scryer:indexer/host@1.1.0": crate::component::scryer::indexer::host,
        "scryer:payload/held@1.0.0": crate::held::imports::scryer::payload::held,
    },
    pub_export_macro: true,
});

impl From<component::InvocationError> for InvocationError {
    fn from(error: component::InvocationError) -> Self {
        match error {
            component::InvocationError::Failed => Self::Failed,
            component::InvocationError::Cancelled => Self::Cancelled,
            component::InvocationError::InvalidResponse => Self::InvalidResponse,
        }
    }
}

/// [`component::dispatch_action`], with the file of a
/// [`GrabReply`](component::GrabReply) moved to the host before the reply is
/// written.
pub async fn dispatch_action<H, F, R>(
    encoded: Vec<u8>,
    handler: H,
) -> Result<Vec<u8>, component::InvocationError>
where
    H: FnOnce(PluginActionRequest) -> F,
    F: Future<Output = Result<R, crate::Error>>,
    R: Into<ActionReply>,
{
    component::dispatch_action(encoded, |request| async move {
        let reply: ActionReply = handler(request).await?.into();
        Ok(reply.hold_file()?)
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use scryer_plugin_sdk::command::PluginActionResponse;

    use super::*;
    use crate::component::{GrabFile, GrabReply, HeldGrabReply};
    use crate::held::HeldPayload;
    use crate::held::tests::{fake, hold, install_fake, ready};

    fn answer<R: Into<ActionReply>>(reply: impl FnOnce() -> crate::FnResult<R>) -> String {
        let request = br#"{"action":"grab"}"#.to_vec();
        let encoded = ready(dispatch_action(request, |_| async { reply() })).unwrap();
        String::from_utf8(encoded).unwrap()
    }

    #[test]
    fn a_held_file_is_named_and_not_released() {
        install_fake();
        let number = hold(b"<nzb/>");
        let reply = HeldGrabReply {
            url: "https://indexer.example/1.nzb?\"".into(),
            method: Some("GET".into()),
            headers: Some(BTreeMap::from([("x-token".into(), "abc".into())])),
            body: HeldPayload::from_request(number).unwrap(),
            file: Some(GrabFile {
                file_name: None,
                content_type: "application/x-nzb".into(),
            }),
        };
        assert_eq!(
            answer(|| Ok(reply)),
            r#"{"ok":{"payload":{"url":"https://indexer.example/1.nzb?\"","method":"GET","headers":{"x-token":"abc"},"held_body":0,"file_name":null,"content_type":"application/x-nzb"}}}"#
        );
        fake(|fake| assert!(fake.released.is_empty()));
    }

    #[test]
    fn a_held_file_without_details_has_only_its_address_and_number() {
        install_fake();
        hold(b"before");
        let reply = HeldGrabReply {
            url: "https://indexer.example/1".into(),
            method: None,
            headers: None,
            body: HeldPayload::from_bytes(b"d4:infoe").unwrap(),
            file: None,
        };
        assert_eq!(
            answer(|| Ok(reply)),
            r#"{"ok":{"payload":{"url":"https://indexer.example/1","held_body":1}}}"#
        );
    }

    #[test]
    fn a_file_in_the_reply_moves_to_the_host() {
        install_fake();
        let reply = GrabReply {
            url: "https://indexer.example/1.nzb".into(),
            body: b"<nzb/>".to_vec(),
            file: Some(GrabFile {
                file_name: Some("Example.nzb".into()),
                content_type: "application/x-nzb".into(),
            }),
            ..GrabReply::default()
        };
        assert_eq!(
            answer(|| Ok(reply)),
            r#"{"ok":{"payload":{"url":"https://indexer.example/1.nzb","held_body":0,"file_name":"Example.nzb","content_type":"application/x-nzb"}}}"#
        );
        fake(|fake| {
            assert_eq!(fake.payloads[&0], b"<nzb/>");
            assert!(fake.released.is_empty());
        });
    }

    #[test]
    fn a_magnet_link_and_a_value_hold_nothing() {
        install_fake();
        assert_eq!(
            answer(|| Ok(GrabReply {
                url: "magnet:?xt=urn:btih:0123".into(),
                ..GrabReply::default()
            })),
            r#"{"ok":{"payload":{"url":"magnet:?xt=urn:btih:0123","body":[]}}}"#
        );
        assert_eq!(
            answer(|| Ok(PluginActionResponse {
                payload: serde_json::json!({"body": [1]}),
            })),
            r#"{"ok":{"payload":{"body":[1]}}}"#
        );
        fake(|fake| assert!(fake.payloads.is_empty()));
    }

    /// The host holds payloads for `grab` and `checkCaptcha` only.
    #[test]
    fn a_file_stays_in_the_reply_when_the_action_holds_nothing() {
        install_fake();
        fake(|fake| fake.not_available = true);
        assert_eq!(
            answer(|| Ok(GrabReply {
                url: "https://indexer.example/1.nzb".into(),
                body: b"<n>".to_vec(),
                ..GrabReply::default()
            })),
            r#"{"ok":{"payload":{"url":"https://indexer.example/1.nzb","body":[60,110,62]}}}"#
        );
    }

    #[test]
    fn a_file_the_host_refuses_is_a_typed_failure() {
        install_fake();
        fake(|fake| fake.limit = Some(3));
        assert_eq!(
            answer(|| Ok(GrabReply {
                url: "https://indexer.example/1.nzb".into(),
                body: b"<nzb/>".to_vec(),
                ..GrabReply::default()
            })),
            r#"{"err":{"code":"permanent","public_message":"the file could not be processed","debug_message":"the payload exceeds the limit of 3 bytes","retry_after_seconds":null,"details":null}}"#
        );
        fake(|fake| assert_eq!(fake.released, [0]));
    }
}
