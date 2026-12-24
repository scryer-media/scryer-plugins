//! What an indexer's action handler answers with, and how it reaches Scryer.

use std::collections::BTreeMap;

use scryer_plugin_sdk::PluginResult;
use scryer_plugin_sdk::command::PluginActionResponse;
use serde::Serialize;

use crate::component::InvocationError;
use crate::json;

/// A fetched NZB or torrent, the answer to the `grab` action.
///
/// Answer with this instead of building a [`PluginActionResponse`] around the
/// bytes: the file is written into the response from where it is, and Scryer
/// receives the same bytes either way.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GrabReply {
    /// The address the file came from, or a magnet link.
    pub url: String,
    /// The method the file was fetched with. Omitted when `None`.
    pub method: Option<String>,
    /// The headers the file was fetched with. Omitted when `None`.
    pub headers: Option<BTreeMap<String, String>>,
    /// The file itself. Empty for a magnet link.
    pub body: Vec<u8>,
    /// What is known about the file. Omitted when `None`.
    pub file: Option<GrabFile>,
}

/// A fetched file that stayed on the host, for
/// [`scryer_indexer_v1_2_component_main!`](crate::scryer_indexer_v1_2_component_main).
///
/// The reply names the body of a [`held::http`](crate::held::http) response
/// instead of carrying the file:
///
/// ```
/// use scryer_plugin_pdk::component::{GrabFile, HeldGrabReply};
/// use scryer_plugin_pdk::held::{self, HeldBody};
/// use scryer_plugin_pdk::{FnResult, HttpRequest};
///
/// async fn grab(url: &str) -> FnResult<HeldGrabReply> {
///     let response = held::http(&HttpRequest::new(url), HeldBody::new(), None)
///         .await?
///         .error_for_status()?;
///     Ok(HeldGrabReply {
///         url: url.to_string(),
///         method: None,
///         headers: None,
///         file: Some(GrabFile {
///             file_name: None,
///             content_type: response
///                 .header("content-type")
///                 .unwrap_or("application/x-nzb")
///                 .to_string(),
///         }),
///         body: response.body,
///     })
/// }
/// # let _ = grab;
/// ```
#[cfg(feature = "payload")]
#[derive(Debug)]
pub struct HeldGrabReply {
    /// The address the file came from.
    pub url: String,
    /// The method the file was fetched with. Omitted when `None`.
    pub method: Option<String>,
    /// The headers the file was fetched with. Omitted when `None`.
    pub headers: Option<BTreeMap<String, String>>,
    /// The file itself.
    pub body: crate::held::HeldPayload,
    /// What is known about the file. Omitted when `None`.
    pub file: Option<GrabFile>,
}

/// The name and type of a [`GrabReply`]'s file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GrabFile {
    /// Written as `null` when the name is not known.
    pub file_name: Option<String>,
    pub content_type: String,
}

/// What an action handler may answer with. [`component::dispatch_action`]
/// takes anything that converts into it.
///
/// [`component::dispatch_action`]: crate::component::dispatch_action
// A held file has one owner, so the reply cannot be cloned with `payload`.
#[cfg_attr(not(feature = "payload"), derive(Clone))]
#[derive(Debug)]
pub enum ActionReply {
    /// Any JSON the action defines.
    Value(PluginActionResponse),
    /// A fetched file.
    Grab(GrabReply),
    /// A fetched file that stayed on the host.
    #[cfg(feature = "payload")]
    HeldGrab(HeldGrabReply),
}

impl From<PluginActionResponse> for ActionReply {
    fn from(response: PluginActionResponse) -> Self {
        Self::Value(response)
    }
}

impl From<GrabReply> for ActionReply {
    fn from(reply: GrabReply) -> Self {
        Self::Grab(reply)
    }
}

#[cfg(feature = "payload")]
impl From<HeldGrabReply> for ActionReply {
    fn from(reply: HeldGrabReply) -> Self {
        Self::HeldGrab(reply)
    }
}

impl ActionReply {
    /// The reply with the file of a [`GrabReply`] on the host, where the world
    /// has held payloads. A magnet link has no file and stays as it is, and so
    /// does the reply to an action the host holds nothing for.
    #[cfg(feature = "payload")]
    pub(crate) fn hold_file(self) -> Result<Self, crate::held::HeldError> {
        use crate::held::{HeldError, HeldPayload};

        match self {
            Self::Grab(reply) if !reply.body.is_empty() => {
                match HeldPayload::from_bytes(&reply.body) {
                    Ok(body) => Ok(Self::HeldGrab(HeldGrabReply {
                        body,
                        url: reply.url,
                        method: reply.method,
                        headers: reply.headers,
                        file: reply.file,
                    })),
                    Err(HeldError::NotAvailable) => Ok(Self::Grab(reply)),
                    Err(error) => Err(error),
                }
            }
            Self::Value(_) | Self::Grab(_) | Self::HeldGrab(_) => Ok(self),
        }
    }

    /// The encoded `PluginResult<PluginActionResponse>` of a successful action.
    pub(crate) fn encode(self) -> Result<Vec<u8>, InvocationError> {
        match self {
            Self::Value(response) => crate::wire::encode(&PluginResult::Ok(response))
                .map_err(|_| InvocationError::Failed),
            Self::Grab(reply) => reply.encode(),
            #[cfg(feature = "payload")]
            Self::HeldGrab(reply) => reply.encode(),
        }
    }
}

/// The members of a [`GrabReply`] that come before its body.
#[derive(Serialize)]
struct Head<'a> {
    url: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    method: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    headers: Option<&'a BTreeMap<String, String>>,
}

impl GrabReply {
    /// Everything but the body goes through the codec. The body is written as
    /// numbers into the one allocation the response needs, at its exact size.
    fn encode(self) -> Result<Vec<u8>, InvocationError> {
        const START: &[u8] = br#"{"ok":{"payload":"#;
        const BODY: &[u8] = br#","body":"#;
        const END: &[u8] = b"}}";

        let head = crate::wire::encode(&Head {
            url: &self.url,
            method: self.method.as_deref(),
            headers: self.headers.as_ref(),
        })
        .map_err(|_| InvocationError::Failed)?;
        // The body's member goes where the head's object ends.
        let head = head.strip_suffix(b"}").ok_or(InvocationError::Failed)?;
        // The file's members, up to the end of the object, follow the body.
        let tail = match &self.file {
            Some(file) => {
                let mut tail = crate::wire::encode(file).map_err(|_| InvocationError::Failed)?;
                *tail.first_mut().ok_or(InvocationError::Failed)? = b',';
                tail
            }
            None => b"}".to_vec(),
        };

        let length = [START.len(), head.len(), BODY.len(), tail.len(), END.len()]
            .into_iter()
            .try_fold(
                json::byte_array_len(&self.body).ok_or(InvocationError::Failed)?,
                usize::checked_add,
            )
            .ok_or(InvocationError::Failed)?;
        let mut encoded = Vec::new();
        encoded
            .try_reserve_exact(length)
            .map_err(|_| InvocationError::Failed)?;
        encoded.extend_from_slice(START);
        encoded.extend_from_slice(head);
        encoded.extend_from_slice(BODY);
        json::push_byte_array(&mut encoded, &self.body);
        encoded.extend_from_slice(&tail);
        encoded.extend_from_slice(END);
        Ok(encoded)
    }
}

#[cfg(feature = "payload")]
impl HeldGrabReply {
    fn encode(self) -> Result<Vec<u8>, InvocationError> {
        #[derive(Serialize)]
        struct Payload<'a> {
            #[serde(flatten)]
            head: Head<'a>,
            held_body: u32,
            #[serde(flatten)]
            file: Option<&'a GrabFile>,
        }
        #[derive(Serialize)]
        struct Response<'a> {
            payload: Payload<'a>,
        }

        let encoded = crate::wire::encode(&PluginResult::Ok(Response {
            payload: Payload {
                head: Head {
                    url: &self.url,
                    method: self.method.as_deref(),
                    headers: self.headers.as_ref(),
                },
                held_body: self.body.number(),
                file: self.file.as_ref(),
            },
        }))
        .map_err(|_| InvocationError::Failed)?;
        // The host takes the file by the number just written.
        let _ = self.body.into_reply();
        Ok(encoded)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use super::*;

    /// The response as it was built before: every byte a [`Value`].
    fn from_values(reply: &GrabReply) -> Vec<u8> {
        let mut payload = Map::new();
        payload.insert("url".into(), json!(reply.url));
        if let Some(method) = &reply.method {
            payload.insert("method".into(), json!(method));
        }
        if let Some(headers) = &reply.headers {
            payload.insert("headers".into(), json!(headers));
        }
        payload.insert("body".into(), json!(reply.body));
        if let Some(file) = &reply.file {
            payload.insert("file_name".into(), json!(file.file_name));
            payload.insert("content_type".into(), json!(file.content_type));
        }
        crate::wire::encode(&PluginResult::Ok(PluginActionResponse {
            payload: Value::Object(payload),
        }))
        .unwrap()
    }

    fn random_bytes(count: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        (0..count)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect()
    }

    /// Text that needs escaping in every member.
    fn headers() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("cookie".to_string(), "a=\"1\"; b=\\\u{1}".to_string()),
            (
                "referer".to_string(),
                "https://tracker.example/é".to_string(),
            ),
        ])
    }

    #[test]
    fn a_reply_with_a_file_keeps_its_wire_bytes() {
        let mut reply = GrabReply {
            url: "https://tracker.example/get?id=1&x=\"y\"".into(),
            body: b"d4:info".to_vec(),
            file: Some(GrabFile {
                file_name: Some("Example \"One\".torrent".into()),
                content_type: "application/x-bittorrent".into(),
            }),
            ..GrabReply::default()
        };
        assert_eq!(
            String::from_utf8(ActionReply::from(reply.clone()).encode().unwrap()).unwrap(),
            r#"{"ok":{"payload":{"url":"https://tracker.example/get?id=1&x=\"y\"","body":[100,52,58,105,110,102,111],"file_name":"Example \"One\".torrent","content_type":"application/x-bittorrent"}}}"#
        );
        reply.file = Some(GrabFile {
            file_name: None,
            content_type: "application/x-bittorrent".into(),
        });
        assert_eq!(
            String::from_utf8(ActionReply::from(reply).encode().unwrap()).unwrap(),
            r#"{"ok":{"payload":{"url":"https://tracker.example/get?id=1&x=\"y\"","body":[100,52,58,105,110,102,111],"file_name":null,"content_type":"application/x-bittorrent"}}}"#
        );
    }

    #[test]
    fn a_reply_with_its_request_keeps_its_wire_bytes() {
        let reply = GrabReply {
            url: "magnet:?xt=urn:btih:0123".into(),
            method: Some("GET".into()),
            headers: Some(BTreeMap::from([("x-token".into(), "abc".into())])),
            ..GrabReply::default()
        };
        assert_eq!(
            String::from_utf8(ActionReply::from(reply).encode().unwrap()).unwrap(),
            r#"{"ok":{"payload":{"url":"magnet:?xt=urn:btih:0123","method":"GET","headers":{"x-token":"abc"},"body":[]}}}"#
        );
    }

    #[test]
    fn every_shape_matches_the_response_built_from_values() {
        let bodies = [
            Vec::new(),
            vec![7],
            (0..=255).collect(),
            random_bytes(300_000),
        ];
        let files = [
            None,
            Some(GrabFile {
                file_name: None,
                content_type: "application/x-nzb".into(),
            }),
            Some(GrabFile {
                file_name: Some("Ex\u{e4}mple\n\\1.nzb".into()),
                content_type: String::new(),
            }),
        ];
        for body in &bodies {
            for method in [None, Some("POST".to_string())] {
                for headers in [None, Some(BTreeMap::new()), Some(headers())] {
                    for file in &files {
                        let reply = GrabReply {
                            url: "https://indexer.example/\"\\\t".into(),
                            method: method.clone(),
                            headers: headers.clone(),
                            body: body.clone(),
                            file: file.clone(),
                        };
                        let expected = from_values(&reply);
                        let shape =
                            format!("{} bytes, {method:?}, {headers:?}, {file:?}", body.len());
                        let encoded = ActionReply::from(reply).encode().unwrap();
                        assert!(encoded == expected, "{shape}");
                    }
                }
            }
        }
    }
}
