//! What code written for both contracts sees where no held payloads exist. No
//! test in this process installs a host.
#![cfg(feature = "payload")]

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use scryer_plugin_pdk::HttpRequest;
use scryer_plugin_pdk::held::{self, HeldBody, HeldError, HeldHttpError, HeldPayload, HeldWriter};

#[test]
fn every_call_answers_not_available() {
    assert!(!held::available());
    assert_eq!(
        HeldPayload::from_request(0).unwrap_err(),
        HeldError::NotAvailable
    );
    assert_eq!(
        HeldPayload::from_bytes(b"x").unwrap_err(),
        HeldError::NotAvailable
    );
    assert_eq!(HeldWriter::new().unwrap_err(), HeldError::NotAvailable);

    let request = HttpRequest::new("https://service.invalid/");
    let response = pin!(held::http(&request, HeldBody::new(), None))
        .poll(&mut Context::from_waker(Waker::noop()));
    let Poll::Ready(Err(error)) = response else {
        panic!("a refusal at once");
    };
    assert_eq!(error, HeldHttpError::Payload(HeldError::NotAvailable));
}
