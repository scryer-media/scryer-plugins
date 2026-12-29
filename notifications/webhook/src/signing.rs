//! Request signing, as the Standard Webhooks specification defines it.
//!
//! A signature is HMAC-SHA256 over `{id}.{timestamp}.{body}`, where the body is
//! the bytes that are sent. The receiver recomputes it from the headers and the
//! body it was given.

use std::collections::BTreeMap;
use std::fmt;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::encode::{base64, base64_decode};

pub const ID_HEADER: &str = "webhook-id";
pub const TIMESTAMP_HEADER: &str = "webhook-timestamp";
pub const SIGNATURE_HEADER: &str = "webhook-signature";

pub const MAX_SECRET_BYTES: usize = 1024;
/// The longest event id sent as it is.
const MAX_ID_BYTES: usize = 256;
/// Marks a secret whose key bytes are written in base64.
const BASE64_SECRET_PREFIX: &str = "whsec_";

/// Why a signing secret cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretIssue {
    TooLong,
    ControlCharacter,
    /// Nothing usable after the `whsec_` prefix.
    NotBase64,
    /// The key was refused by the signature algorithm.
    Unusable,
}

impl fmt::Display for SecretIssue {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => write!(out, "is longer than {MAX_SECRET_BYTES} bytes"),
            Self::ControlCharacter => out.write_str("contains a control character"),
            Self::NotBase64 => {
                write!(out, "is not valid base64 after {BASE64_SECRET_PREFIX}")
            }
            Self::Unusable => out.write_str("cannot be used as a signing key"),
        }
    }
}

/// The host's clock is set before 1970, so a request cannot be dated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockBeforeEpoch;

/// The key of the channel. It is a secret, so it has no `Debug`.
pub struct SigningKey(Hmac<Sha256>);

impl SigningKey {
    /// A secret is the key itself, or `whsec_` and the key in base64.
    pub fn parse(secret: &str) -> Result<Self, SecretIssue> {
        if secret.len() > MAX_SECRET_BYTES {
            return Err(SecretIssue::TooLong);
        }
        if secret.chars().any(char::is_control) {
            return Err(SecretIssue::ControlCharacter);
        }
        let mac = match secret.strip_prefix(BASE64_SECRET_PREFIX) {
            Some(encoded) => {
                let key = base64_decode(encoded)
                    .filter(|key| !key.is_empty())
                    .ok_or(SecretIssue::NotBase64)?;
                Hmac::new_from_slice(&key)
            }
            None => Hmac::new_from_slice(secret.as_bytes()),
        };
        mac.map(Self).map_err(|_| SecretIssue::Unusable)
    }

    /// The value of the signature header.
    fn sign(&self, id: &str, timestamp: u64, body: &[u8]) -> String {
        let mut mac = self.0.clone();
        mac.update(id.as_bytes());
        mac.update(format!(".{timestamp}.").as_bytes());
        mac.update(body);
        format!("v1,{}", base64(&mac.finalize().into_bytes()))
    }

    /// Adds the three signing headers for `body`, which must be sent unchanged.
    pub fn add_headers(
        &self,
        headers: &mut BTreeMap<String, String>,
        event_id: Option<&str>,
        timestamp: u64,
        body: &[u8],
    ) {
        let id = message_id(event_id);
        let signature = self.sign(&id, timestamp, body);
        headers.insert(ID_HEADER.to_string(), id);
        headers.insert(TIMESTAMP_HEADER.to_string(), timestamp.to_string());
        headers.insert(SIGNATURE_HEADER.to_string(), signature);
    }
}

/// Seconds since the start of 1970, from the host's clock.
pub fn unix_seconds() -> Result<u64, ClockBeforeEpoch> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .map_err(|_| ClockBeforeEpoch)
}

/// The id of a message: the event's own, so that every attempt to deliver one
/// event carries the same id, or a random one for an event without an id.
///
/// An id that a header cannot carry is sent as its digest, which is the same
/// for every attempt too. So is one with a full stop, which separates the parts
/// of the signed text.
fn message_id(event_id: Option<&str>) -> String {
    match event_id.filter(|id| !id.is_empty()) {
        None => random_id(),
        Some(id)
            if id.len() <= MAX_ID_BYTES
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() && byte != b'.') =>
        {
            id.to_string()
        }
        Some(id) => {
            let digest = Sha256::digest(id.as_bytes());
            digest.iter().fold("msg_".to_string(), |text, byte| {
                text + &format!("{byte:02x}")
            })
        }
    }
}

/// An id that does not repeat. Each `RandomState` has keys of its own, seeded
/// by the host. The id only has to be unique; it is not a secret.
fn random_id() -> String {
    let part = || RandomState::new().build_hasher().finish();
    format!("msg_{:016x}{:016x}", part(), part())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "evt-1";
    const TIMESTAMP: u64 = 1_777_464_000;
    const BODY: &str = r#"{"event_type":"test","summary_title":"Test Notification"}"#;

    fn key(secret: &str) -> SigningKey {
        match SigningKey::parse(secret) {
            Ok(key) => key,
            Err(issue) => panic!("refused: {issue}"),
        }
    }

    fn refusal(secret: &str) -> SecretIssue {
        match SigningKey::parse(secret) {
            Ok(_) => panic!("the secret must be refused"),
            Err(issue) => issue,
        }
    }

    #[test]
    fn signatures_match_vectors_computed_elsewhere() {
        for (secret, id, timestamp, body, signature) in [
            (
                "synthetic-signing-key",
                ID,
                TIMESTAMP,
                BODY,
                "v1,rHVbd/NDD79he8r8iApgPknWRUv3VdPnEPfucrvrcZw=",
            ),
            (
                "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
                ID,
                TIMESTAMP,
                BODY,
                "v1,+BdGj9+YpnjL8nJtjSsTuW5PfikLqYeKb+dBZXqcTqQ=",
            ),
            // The example of the Standard Webhooks reference libraries.
            (
                "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
                "msg_p5jXN8AQM9LWM0D4loKWxJek",
                1_614_265_330,
                r#"{"test": 2432232314}"#,
                "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=",
            ),
        ] {
            assert_eq!(key(secret).sign(id, timestamp, body.as_bytes()), signature);
        }
    }

    #[test]
    fn the_readme_shows_the_vector_the_tests_check() {
        let readme = include_str!("../README.md");
        for part in [
            "synthetic-signing-key",
            "webhook-id: evt-1",
            "webhook-timestamp: 1777464000",
            BODY,
            "webhook-signature: v1,rHVbd/NDD79he8r8iApgPknWRUv3VdPnEPfucrvrcZw=",
        ] {
            assert!(readme.contains(part), "{part}");
        }
    }

    #[test]
    fn a_change_to_any_signed_part_changes_the_signature() {
        let key = key("synthetic-signing-key");
        let signature = key.sign(ID, TIMESTAMP, BODY.as_bytes());
        assert_ne!(key.sign("evt-2", TIMESTAMP, BODY.as_bytes()), signature);
        assert_ne!(key.sign(ID, TIMESTAMP + 1, BODY.as_bytes()), signature);
        assert_ne!(key.sign(ID, TIMESTAMP, b"{}"), signature);
    }

    #[test]
    fn unusable_secrets_are_refused() {
        for secret in [
            "whsec_",
            "whsec_not base64",
            "whsec_AAE*",
            "whsec_A",
            "whsec_====",
        ] {
            assert_eq!(refusal(secret), SecretIssue::NotBase64, "{secret}");
        }
        assert_eq!(refusal("one\ntwo"), SecretIssue::ControlCharacter);
        assert_eq!(
            refusal(&"k".repeat(MAX_SECRET_BYTES + 1)),
            SecretIssue::TooLong
        );
        key(&"k".repeat(MAX_SECRET_BYTES));
    }

    #[test]
    fn an_event_keeps_its_id_and_others_get_one_of_their_own() {
        assert_eq!(message_id(Some(ID)), ID);

        let digest = "msg_83b6eac897f15d40f8a16ad806f01f6c0e5048118e9fb3dfb737d4a25f4f1086";
        assert_eq!(message_id(Some("evt 1é")), digest);
        let long = "e".repeat(MAX_ID_BYTES + 1);
        for unusable in ["a.b", "a\r\nX-Other: b", long.as_str()] {
            let id = message_id(Some(unusable));
            assert_eq!(id.len(), digest.len());
            assert_eq!(message_id(Some(unusable)), id);
        }

        for absent in [None, Some("")] {
            let id = message_id(absent);
            assert_eq!(id.len(), "msg_".len() + 32);
            assert!(id.starts_with("msg_"));
            assert_ne!(message_id(absent), id);
        }
    }
}
