//! What the download client plugins share about sending a torrent or an NZB.

use std::fmt;
use std::io::{self, Write};

use scryer_plugin_pdk::host::{HostCallError, HostTransportError};
use scryer_plugin_pdk::payload::{Payload, PayloadError};
use scryer_plugin_pdk::runtime::HostError;
use scryer_plugin_pdk::{Error, plugin_error};
use scryer_plugin_sdk::PluginErrorCode;
use sha1::{Digest, Sha1};

/// Why a request got no answer although no service refused it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestFailure {
    /// Scryer refused to send it, and does so again on every try.
    Refused,
    /// Scryer could not complete it this time.
    Incomplete,
}

/// The failure of a request that never became an exchange with the client.
/// None for a failure on the way to the client, a timeout included, which
/// `plugin_error_from` classifies.
#[must_use]
pub fn request_failure(error: &Error) -> Option<RequestFailure> {
    if let Some(error) = error.downcast_ref::<HostCallError>() {
        return match error {
            HostCallError::Transport(HostTransportError::InvalidRequest)
            | HostCallError::Encode(_) => Some(RequestFailure::Refused),
            HostCallError::Transport(HostTransportError::Failed)
            | HostCallError::Unavailable
            | HostCallError::Decode(_)
            | HostCallError::ResponseTooLarge(_)
            | HostCallError::UnexpectedResponse(_) => Some(RequestFailure::Incomplete),
            HostCallError::Service(_) => None,
        };
    }
    if let Some(error) = error.downcast_ref::<PayloadError>() {
        return match error {
            PayloadError::NoPayload
            | PayloadError::RepeatedPayload
            | PayloadError::PartsTooLarge
            | PayloadError::InvalidEncoding
            | PayloadError::Incomplete => Some(RequestFailure::Refused),
            PayloadError::Transport(error) => host_failure(error),
        };
    }
    error.downcast_ref::<HostError>().and_then(host_failure)
}

fn host_failure(error: &HostError) -> Option<RequestFailure> {
    match error {
        HostError::InvalidRequest => Some(RequestFailure::Refused),
        HostError::ForbiddenOrigin
        | HostError::Cancelled
        | HostError::ResponseTooLarge
        | HostError::Capacity => Some(RequestFailure::Incomplete),
        HostError::Timeout | HostError::Transport => None,
    }
}

/// `error`, or a permanent failure that says `message` when Scryer refused to
/// send the request: it does so again on every try.
#[must_use]
pub fn refusal_is_permanent(error: Error, message: &str) -> Error {
    if request_failure(&error) == Some(RequestFailure::Refused) {
        plugin_error(PluginErrorCode::Permanent, message)
            .debug(format!("{error:#}"))
            .into_error()
    } else {
        error
    }
}

/// The v1 info hash of a torrent file in lowercase hex: SHA-1 over the
/// bencoded `info` value as it stands in the file. None when the file has no
/// such value.
pub fn torrent_info_hash(torrent: &Payload) -> Result<Option<String>, PayloadError> {
    let Some(info) = torrent.bencoded_value(&["info"])? else {
        return Ok(None);
    };
    let mut hasher = Sha1::new();
    for chunk in torrent.chunks_in(info) {
        hasher.update(chunk?);
    }
    Ok(Some(
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    ))
}

/// Which side of [`copy_payload`] failed.
#[derive(Debug)]
pub enum CopyError {
    Payload(PayloadError),
    Write(io::Error),
}

impl fmt::Display for CopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Payload(error) => error.fmt(f),
            Self::Write(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for CopyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Payload(error) => Some(error),
            Self::Write(error) => Some(error),
        }
    }
}

/// Write the whole of `payload` to `out`, one chunk at a time.
pub fn copy_payload(payload: &Payload, out: &mut impl Write) -> Result<(), CopyError> {
    for chunk in payload.chunks() {
        out.write_all(&chunk.map_err(CopyError::Payload)?)
            .map_err(CopyError::Write)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_request_is_told_apart_from_an_incomplete_one() {
        for error in [
            Error::new(HostCallError::Transport(HostTransportError::InvalidRequest)),
            Error::new(HostError::InvalidRequest),
            Error::new(PayloadError::PartsTooLarge),
            Error::new(PayloadError::Transport(HostError::InvalidRequest)),
        ] {
            assert_eq!(request_failure(&error), Some(RequestFailure::Refused));
        }
        for error in [
            Error::new(HostCallError::Transport(HostTransportError::Failed)),
            Error::new(HostCallError::Unavailable),
            Error::new(HostError::ForbiddenOrigin),
            Error::new(HostError::Cancelled),
            Error::new(HostError::ResponseTooLarge),
            Error::new(HostError::Capacity),
        ] {
            assert_eq!(request_failure(&error), Some(RequestFailure::Incomplete));
        }
        for error in [
            Error::new(HostError::Timeout),
            Error::new(HostError::Transport),
            Error::msg("no answer"),
        ] {
            assert_eq!(request_failure(&error), None);
        }
    }

    #[test]
    fn a_failure_is_found_under_its_context() {
        let error = Error::new(HostError::InvalidRequest).context("the request failed");
        assert_eq!(request_failure(&error), Some(RequestFailure::Refused));
    }

    #[test]
    fn only_a_refusal_becomes_permanent() {
        let coded = |error: Error| {
            let error = scryer_plugin_pdk::error::plugin_error_from(&refusal_is_permanent(
                error,
                "the file may be too large",
            ));
            (error.code, error.public_message)
        };
        assert_eq!(
            coded(Error::new(PayloadError::Transport(
                HostError::InvalidRequest
            ))),
            (
                PluginErrorCode::Permanent,
                "the file may be too large".to_string()
            )
        );
        assert_eq!(
            coded(Error::new(HostError::Transport)).0,
            PluginErrorCode::UpstreamUnavailable
        );
    }

    /// `d4:infod6:lengthi1e4:name1:aee`, whose `info` value is the 22 bytes
    /// `d6:lengthi1e4:name1:ae`.
    const TORRENT: &str = "ZDQ6aW5mb2Q2Omxlbmd0aGkxZTQ6bmFtZTE6YWVl";

    #[test]
    fn the_info_value_is_hashed_as_it_stands_in_the_file() {
        let torrent = Payload::from_base64(TORRENT.to_string()).expect("base64");
        assert_eq!(
            torrent_info_hash(&torrent).expect("readable").as_deref(),
            Some("8aa9d3c65b0164d222d9b2527a70f125668575ef")
        );
    }

    #[test]
    fn a_file_without_an_info_value_has_no_hash() {
        // "not a torrent"
        let file = Payload::from_base64("bm90IGEgdG9ycmVudA==".to_string()).expect("base64");
        assert_eq!(torrent_info_hash(&file), Ok(None));
    }

    #[test]
    fn a_payload_is_copied_whole() {
        let file = Payload::from_base64("bm90IGEgdG9ycmVudA==".to_string()).expect("base64");
        let mut out = Vec::new();
        copy_payload(&file, &mut out).expect("a write into memory");
        assert_eq!(out, b"not a torrent");

        let mut full: &mut [u8] = &mut [0; 4];
        assert!(matches!(
            copy_payload(&file, &mut full),
            Err(CopyError::Write(error)) if error.kind() == io::ErrorKind::WriteZero
        ));
    }
}
