use std::cell::RefCell;
use std::sync::MutexGuard;

use super::*;
use crate::host::{HostCallError, HostTransportError};
use crate::{PluginErrorCode, PluginHostRequest, PluginHostResponse, PluginResult};

/// Both registries are process-wide, so a test that installs a host holds this.
fn lock() -> MutexGuard<'static, ()> {
    let guard = crate::host::tests::lock_registry();
    *PAYLOAD_HOST.write().unwrap_or_else(PoisonError::into_inner) = None;
    SENT.take();
    guard
}

thread_local! {
    static SENT: RefCell<Vec<(PluginHttpRequest, Vec<BodyPart>)>> = const { RefCell::new(Vec::new()) };
}

fn response(status: u16) -> PluginHttpResponse {
    PluginHttpResponse {
        status,
        headers: [("X-Test".to_string(), "one".to_string())].into(),
        body: b"done".to_vec(),
    }
}

/// The 1.0 host: decodes the encoded request and records it.
fn encoded_host(request: &[u8]) -> Result<Vec<u8>, HostTransportError> {
    let Ok(PluginHostRequest::Http(request)) = postcard::from_bytes(request) else {
        return Err(HostTransportError::InvalidRequest);
    };
    SENT.with_borrow_mut(|sent| sent.push((request, Vec::new())));
    postcard::to_allocvec(&PluginHostResponse::Http(PluginResult::Ok(response(200))))
        .map_err(|_| HostTransportError::Failed)
}

const HELD: &[u8] = b"d4:infod4:name4:testee";

fn held_read(offset: u64, length: u32) -> Vec<u8> {
    let rest = &HELD[HELD.len().min(offset as usize)..];
    // Never as much as was asked for, which is not the end.
    rest[..rest.len().min(length as usize).min(5)].to_vec()
}

fn held_http(
    request: &PluginHttpRequest,
    parts: &[BodyPart],
) -> Result<PluginHttpResponse, PayloadError> {
    SENT.with_borrow_mut(|sent| sent.push((request.clone(), parts.to_vec())));
    Ok(response(200))
}

fn held() -> PayloadHost {
    PayloadHost {
        info: || Some(HELD.len() as u64),
        read: held_read,
        http: held_http,
    }
}

fn guest(bytes: &[u8]) -> Payload {
    Payload::from_base64(STANDARD.encode(bytes)).expect("valid base64")
}

fn collect(payload: &Payload) -> Vec<u8> {
    payload
        .chunks()
        .collect::<Result<Vec<_>, _>>()
        .expect("every chunk reads")
        .concat()
}

fn add(source: &str) -> PluginDownloadClientAddRequest {
    let json = format!(
        r#"{{"source":{source},"release":{{"release_title":"Example"}},"title":{{"title_name":"Example","media_facet":"movie"}},"routing":{{}}}}"#
    );
    crate::json::from_slice(json.as_bytes()).expect("an add request")
}

fn post() -> HttpRequest {
    HttpRequest::new("https://client.invalid/add").with_method("POST")
}

#[test]
fn a_1_0_add_gives_up_its_base64_field() {
    let _guard = lock();
    let mut request = add(r#"{"kind":"torrent_bytes","torrent_bytes_base64":"dG9ycmVudA=="}"#);
    let payload = Payload::take(&mut request).unwrap().expect("a payload");
    assert!(!payload.held_by_host());
    assert_eq!(payload.len(), 7);
    assert_eq!(collect(&payload), b"torrent");
    assert_eq!(request.source.torrent_bytes_base64, None);

    let mut request = add(r#"{"kind":"nzb","nzb_bytes_base64":"bnpi"}"#);
    let payload = Payload::take(&mut request).unwrap().expect("a payload");
    assert_eq!(collect(&payload), b"nzb");
}

#[test]
fn a_1_1_add_finds_the_payload_on_the_host() {
    let _guard = lock();
    install_payload_host(held());
    let payload = Payload::take(&mut add(r#"{"kind":"torrent_bytes"}"#))
        .unwrap()
        .expect("a payload");
    assert!(payload.held_by_host());
    assert_eq!(payload.len(), 22);
    assert_eq!(collect(&payload), HELD);
    assert_eq!(
        format!("{payload:?}"),
        "Payload { held_by_host: true, length: 22 }"
    );
}

#[test]
fn an_add_without_a_file_has_no_payload() {
    let _guard = lock();
    let magnet = r#"{"kind":"magnet_uri","magnet_uri":"magnet:?xt=urn:btih:00"}"#;
    assert!(Payload::take(&mut add(magnet)).unwrap().is_none());
    install_payload_host(PayloadHost {
        info: || None,
        ..held()
    });
    assert!(Payload::take(&mut add(magnet)).unwrap().is_none());
}

/// A 1.1 component without the capability gets the request of 1.0.
#[test]
fn a_base64_field_is_used_even_when_the_1_1_hook_is_installed() {
    let _guard = lock();
    install_payload_host(PayloadHost {
        info: || None,
        ..held()
    });
    let mut request = add(r#"{"kind":"torrent_bytes","torrent_bytes_base64":"dG9ycmVudA=="}"#);
    let payload = Payload::take(&mut request).unwrap().expect("a payload");
    assert!(!payload.held_by_host());
}

#[test]
fn text_that_is_not_padded_standard_base64_is_refused() {
    for text in [
        "dG9y cmVu",
        "dG9ycmVudA",
        "dG9ycmVudA==dG9y",
        "_-_-",
        "====",
        "dG9ycmVudB==",
    ] {
        assert_eq!(
            Payload::from_base64(text.to_string()).err(),
            Some(PayloadError::InvalidEncoding),
            "{text}"
        );
    }
    // Padding at the end of an inner piece.
    let mut text = STANDARD.encode(vec![1_u8; 3071]);
    assert_eq!(text.len(), 4096);
    text.push_str("dG9y");
    assert_eq!(
        Payload::from_base64(text).err(),
        Some(PayloadError::InvalidEncoding)
    );
}

#[test]
fn every_offset_and_length_reads_the_same_bytes() {
    for size in [0_usize, 1, 2, 3, 4, 10, 11, 12] {
        let bytes: Vec<u8> = (0..size as u8).collect();
        let payload = guest(&bytes);
        assert_eq!(payload.len(), size as u64);
        assert_eq!(payload.is_empty(), size == 0);
        for offset in 0..size + 2 {
            for length in 0..size + 2 {
                let start = offset.min(size);
                let end = (offset + length).min(size).max(start);
                assert_eq!(
                    payload.read(offset as u64, length).unwrap(),
                    bytes[start..end],
                    "{size} {offset} {length}"
                );
            }
        }
        assert!(payload.read(u64::MAX, 1).unwrap().is_empty());
    }
}

#[test]
fn reads_and_chunks_are_bounded_and_complete() {
    let bytes: Vec<u8> = (0..MAX_READ_BYTES + 7)
        .map(|index| (index % 251) as u8)
        .collect();
    let payload = guest(&bytes);
    assert_eq!(payload.read(0, usize::MAX).unwrap().len(), 1_048_576);
    let sizes: Vec<usize> = payload.chunks().map(|chunk| chunk.unwrap().len()).collect();
    assert_eq!(sizes, [262_144, 262_144, 262_144, 262_144, 7]);
    assert!(collect(&payload) == bytes);
    let range: Vec<u8> = payload
        .chunks_in(262_143..262_146)
        .flat_map(Result::unwrap)
        .collect();
    assert_eq!(range, bytes[262_143..262_146]);
    assert_eq!(payload.chunks_in(1_048_583..2_000_000).count(), 0);
}

#[test]
fn a_host_that_stops_early_is_an_error_and_not_the_end() {
    let _guard = lock();
    install_payload_host(PayloadHost {
        info: || Some(30),
        ..held()
    });
    let payload = Payload::host_held().expect("a payload");
    let chunks: Vec<_> = payload.chunks().collect();
    assert_eq!(chunks.last(), Some(&Err(PayloadError::Incomplete)));
    assert_eq!(chunks.len(), 6);
}

#[test]
fn a_1_0_request_carries_the_parts_in_order() {
    let _guard = lock();
    crate::host::install_host_call(encoded_host);
    let payload = guest(b"\x00torrent\xff");
    let raw = PayloadBody::new()
        .bytes("--b\r\n")
        .payload()
        .bytes("\r\n--b--");
    let text = PayloadBody::new()
        .bytes("<base64>")
        .payload_base64()
        .bytes("</base64>");
    let response = raw.send(&post(), Some(&payload)).unwrap();
    assert_eq!(response.status_code(), 200);
    assert_eq!(response.header("X-Test"), Some("one"));
    assert_eq!(response.body_bytes(), b"done");
    // The same payload and body again, as after a refused session.
    raw.send(&post(), Some(&payload)).unwrap();
    text.send(&post(), Some(&payload)).unwrap();
    PayloadBody::new().send(&post(), Some(&payload)).unwrap();

    let sent = SENT.take();
    let bodies: Vec<&[u8]> = sent.iter().map(|(sent, _)| sent.body.as_slice()).collect();
    assert_eq!(
        bodies,
        [
            b"--b\r\n\x00torrent\xff\r\n--b--".as_slice(),
            b"--b\r\n\x00torrent\xff\r\n--b--",
            b"<base64>AHRvcnJlbnT/</base64>",
            b"",
        ]
    );
    assert_eq!(sent[0].0.url, "https://client.invalid/add");
    assert_eq!(sent[0].0.method.as_deref(), Some("POST"));
}

#[test]
fn a_body_without_the_payload_is_sent_without_one() {
    let _guard = lock();
    crate::host::install_host_call(encoded_host);
    PayloadBody::new()
        .bytes("urls=magnet")
        .send(&post(), None)
        .unwrap();
    assert_eq!(SENT.take()[0].0.body, b"urls=magnet");
    for body in [
        PayloadBody::new().payload(),
        PayloadBody::new().payload_base64(),
    ] {
        let error = body.send(&post(), None).unwrap_err();
        assert_eq!(
            error.downcast_ref::<PayloadError>(),
            Some(&PayloadError::NoPayload)
        );
    }
    assert!(SENT.take().is_empty());
}

/// Every size at which the length before the body grows by a byte.
#[test]
fn a_1_0_body_is_encoded_as_postcard_encodes_it() {
    let _guard = lock();
    crate::host::install_host_call(encoded_host);
    for size in [0_usize, 1, 127, 128, 16_383, 16_384, 2_097_152] {
        let bytes: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        PayloadBody::new()
            .payload()
            .send(&post(), Some(&guest(&bytes)))
            .unwrap();
        let sent = SENT.take();
        assert!(sent[0].0.body == bytes, "{size}");
    }
}

#[test]
fn a_1_1_request_hands_the_parts_to_the_host() {
    let _guard = lock();
    install_payload_host(held());
    let payload = Payload::host_held().expect("a payload");
    let body = PayloadBody::new().bytes("a").payload().bytes("").bytes("b");
    let response = body
        .send(&post().with_header("X-Id", "1"), Some(&payload))
        .unwrap();
    assert_eq!(response.body_bytes(), b"done");
    let sent = SENT.take();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0.headers["X-Id"], "1");
    assert!(sent[0].0.body.is_empty());
    assert_eq!(
        sent[0].1,
        [
            BodyPart::Bytes(b"a".to_vec()),
            BodyPart::Payload,
            BodyPart::Bytes(b"b".to_vec()),
        ]
    );
}

#[test]
fn a_body_is_refused_alike_on_both_contracts() {
    let _guard = lock();
    crate::host::install_host_call(encoded_host);
    install_payload_host(held());
    for payload in [guest(b"torrent"), Payload::host_held().unwrap()] {
        let refused = |body: PayloadBody| {
            body.send(&post(), Some(&payload))
                .unwrap_err()
                .downcast_ref::<PayloadError>()
                .copied()
        };
        assert_eq!(
            refused(PayloadBody::new().payload().payload_base64()),
            Some(PayloadError::RepeatedPayload)
        );
        // 26 bytes of URL and 4 of method are counted with the parts.
        let own = |size: usize| PayloadBody::new().payload().bytes(vec![0; size]);
        assert_eq!(
            refused(own(17 * 1024 * 1024 - 29)),
            Some(PayloadError::PartsTooLarge)
        );
        assert_eq!(SENT.take().len(), 0);
        own(17 * 1024 * 1024 - 30)
            .send(&post(), Some(&payload))
            .unwrap();
        assert_eq!(SENT.take().len(), 1);
    }
}

#[test]
fn a_transport_failure_keeps_its_type() {
    let _guard = lock();
    install_payload_host(PayloadHost {
        http: |_, _| Err(PayloadError::Transport(HostError::Timeout)),
        ..held()
    });
    let body = PayloadBody::new().payload();
    let payload = Payload::host_held().expect("a payload");
    let error = body.send(&post(), Some(&payload)).unwrap_err();
    assert_eq!(error.downcast_ref::<HostError>(), Some(&HostError::Timeout));
    let reported = crate::error::plugin_error_from(&error);
    assert_eq!(
        reported.public_message,
        "the request to the service timed out"
    );

    crate::host::install_host_call(|_| Err(HostTransportError::Failed));
    let error = body.send(&post(), Some(&guest(b"torrent"))).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<HostCallError>(),
        Some(HostCallError::Transport(HostTransportError::Failed))
    ));
}

#[test]
fn a_payload_that_cannot_be_used_is_a_permanent_failure() {
    let error = crate::Error::from(PayloadError::InvalidEncoding);
    let reported = crate::error::plugin_error_from(&error);
    assert_eq!(reported.code, PluginErrorCode::Permanent);
}

#[test]
fn json_takes_the_payload_where_the_placeholder_is() {
    let _guard = lock();
    crate::host::install_host_call(encoded_host);
    let body = PayloadBody::new()
        .json(&(JSON_PLACEHOLDER, "a \"scryer:payload-base64:0\" b"))
        .unwrap();
    body.send(&post(), Some(&guest(b"torrent"))).unwrap();
    assert_eq!(
        String::from_utf8(SENT.take().remove(0).0.body).unwrap(),
        r#"["dG9ycmVudA==","a \"scryer:payload-base64:0\" b"]"#
    );
}

#[test]
fn json_text_that_equals_the_placeholder_stays_text() {
    let sent = |body: PayloadBody| {
        let _guard = lock();
        crate::host::install_host_call(encoded_host);
        body.send(&post(), Some(&guest(b"torrent"))).unwrap();
        String::from_utf8(SENT.take().remove(0).0.body).unwrap()
    };
    let one = ("scryer:payload-base64:0", JSON_PLACEHOLDER);
    let two = (
        ["scryer:payload-base64:1", "scryer:payload-base64:0"],
        JSON_PLACEHOLDER,
        "scryer:payload-base64:0",
    );
    assert_eq!(
        sent(PayloadBody::new().json(&one).unwrap()),
        r#"["scryer:payload-base64:0","dG9ycmVudA=="]"#
    );
    assert_eq!(
        sent(PayloadBody::new().json(&two).unwrap()),
        r#"[["scryer:payload-base64:1","scryer:payload-base64:0"],"dG9ycmVudA==","scryer:payload-base64:0"]"#
    );
    assert_eq!(
        PayloadBody::new().json(&"scryer:payload-base64:0").unwrap(),
        PayloadBody::new().bytes(r#""scryer:payload-base64:0""#)
    );
}

#[test]
fn a_read_is_as_long_as_asked_for_through_short_host_reads() {
    let _guard = lock();
    install_payload_host(held());
    let payload = Payload::host_held().expect("a payload");
    assert_eq!(payload.read(1, 12).unwrap(), b"4:infod4:nam");
    assert_eq!(payload.read(15, 100).unwrap(), b":testee");
    assert_eq!(payload.read(22, 1).unwrap(), b"");
}

#[test]
fn json_with_two_placeholders_is_refused_when_sent() {
    let body = PayloadBody::new()
        .json(&[JSON_PLACEHOLDER, JSON_PLACEHOLDER])
        .unwrap();
    let error = body.send(&post(), Some(&guest(b"torrent"))).unwrap_err();
    assert_eq!(
        error.downcast_ref::<PayloadError>(),
        Some(&PayloadError::RepeatedPayload)
    );
}

fn info_value(torrent: &[u8]) -> Option<Vec<u8>> {
    let payload = guest(torrent);
    let range = payload.bencoded_value(&["info"]).unwrap()?;
    Some(payload.chunks_in(range).flat_map(Result::unwrap).collect())
}

#[test]
fn the_info_dictionary_is_found_without_reading_the_strings() {
    assert_eq!(
        info_value(b"d8:announce3:foo4:infod6:lengthi12e4:name4:teste3:zzzi1ee"),
        Some(b"d6:lengthi12e4:name4:teste".to_vec())
    );
    // A key inside another value, or inside a string, is not the key.
    assert_eq!(
        info_value(b"d1:ad4:infoi1ee1:b6:4:info4:infoli-2el1:xeee"),
        Some(b"li-2el1:xee".to_vec())
    );
    // A string longer than the window.
    let mut torrent = b"d6:pieces100000:".to_vec();
    torrent.extend(vec![b'e'; 100_000]);
    torrent.extend(b"4:infode1:zi1ee");
    assert_eq!(info_value(&torrent), Some(b"de".to_vec()));
}

#[test]
fn a_path_reaches_into_the_info_dictionary() {
    let payload = guest(b"d4:infod12:meta versioni2e6:pieces2:abe6:pieces1:xe");
    let at = |path: &[&str]| payload.bencoded_value(path).unwrap();
    assert_eq!(at(&["info", "meta version"]), Some(23..26));
    assert_eq!(at(&["info", "pieces"]), Some(34..38));
    assert_eq!(at(&["pieces"]), Some(47..50));
    assert_eq!(at(&["info", "files"]), None);
    assert_eq!(at(&["pieces", "x"]), None);
    assert_eq!(at(&[]), None);
}

#[test]
fn what_is_not_a_whole_dictionary_with_the_key_has_no_value() {
    for torrent in [
        b"".as_slice(),
        b"de",
        b"li1ee",
        b"d4:name4:teste",
        b"d4:infod6:length",
        b"d4:info9:teste",
        b"d4:infoie",
        b"d4:infoe",
        b"d99999999999999999999999999999999999999999:",
        b"d18446744073709551615:a",
        b"<html></html>",
    ] {
        assert_eq!(info_value(torrent), None, "{torrent:?}");
    }
    // Depth costs a counter, not a stack frame.
    let mut deep = b"d4:info".to_vec();
    deep.extend(vec![b'l'; 200_000]);
    assert_eq!(info_value(&deep), None);
}
