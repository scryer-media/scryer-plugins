use std::cell::RefCell;
use std::collections::BTreeMap;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use super::*;

/// A host with the limits a test needs, one for each test: a test runs on one
/// thread and starts with [`install_fake`].
#[derive(Default)]
pub(crate) struct Fake {
    next: u32,
    pub(crate) payloads: BTreeMap<u32, Vec<u8>>,
    pub(crate) released: Vec<u32>,
    pub(crate) appended: Vec<usize>,
    /// The most bytes one read returns, when not what was asked for.
    pub(crate) read_at_most: Option<usize>,
    pub(crate) limit: Option<u64>,
    /// The operation has no payloads.
    pub(crate) not_available: bool,
    sent: Vec<HostHttpRequest>,
    answers: Vec<Result<HostHttpResponse, HeldHttpError>>,
    opened: Vec<HostExtractRequest>,
    files: Vec<Result<Vec<HostExtractedFile>, ExtractError>>,
}

thread_local! {
    static FAKE: RefCell<Fake> = RefCell::new(Fake::default());
}

struct FakeHost;

impl HeldHost for FakeHost {
    fn length(&self, payload: u32) -> Result<u64, HeldError> {
        fake(|fake| match fake.payloads.get(&payload) {
            Some(bytes) => Ok(bytes.len() as u64),
            None => Err(HeldError::UnknownPayload),
        })
    }

    fn read(&self, payload: u32, offset: u64, length: u32) -> Result<Vec<u8>, HeldError> {
        fake(|fake| {
            let bytes = fake
                .payloads
                .get(&payload)
                .ok_or(HeldError::UnknownPayload)?;
            let rest = bytes.get(offset as usize..).unwrap_or_default();
            let count = rest
                .len()
                .min(length as usize)
                .min(fake.read_at_most.unwrap_or(MAX_READ_BYTES));
            Ok(rest[..count].to_vec())
        })
    }

    fn create(&self) -> Result<u32, HeldError> {
        if fake(|fake| fake.not_available) {
            return Err(HeldError::NotAvailable);
        }
        Ok(hold(&[]))
    }

    fn append(&self, payload: u32, bytes: &[u8]) -> Result<(), HeldError> {
        fake(|fake| {
            fake.appended.push(bytes.len());
            let held = fake
                .payloads
                .get_mut(&payload)
                .ok_or(HeldError::UnknownPayload)?;
            if let Some(limit) = fake.limit
                && (held.len() + bytes.len()) as u64 > limit
            {
                return Err(HeldError::TooLarge(limit));
            }
            held.extend_from_slice(bytes);
            Ok(())
        })
    }

    fn release(&self, payload: u32) {
        fake(|fake| {
            fake.payloads.remove(&payload);
            fake.released.push(payload);
        });
    }
}

impl HeldHttpHost for FakeHost {
    fn http(
        &self,
        request: HostHttpRequest,
    ) -> BoxFuture<'_, Result<HostHttpResponse, HeldHttpError>> {
        Box::pin(async move {
            fake(|fake| {
                fake.sent.push(request);
                fake.answers.remove(0)
            })
        })
    }
}

impl HeldArchiveHost for FakeHost {
    fn extract(
        &self,
        request: HostExtractRequest,
    ) -> BoxFuture<'_, Result<Vec<HostExtractedFile>, ExtractError>> {
        Box::pin(async move {
            fake(|fake| {
                fake.opened.push(request);
                fake.files.remove(0)
            })
        })
    }
}

pub(crate) fn fake<T>(with: impl FnOnce(&mut Fake) -> T) -> T {
    FAKE.with_borrow_mut(with)
}

/// Bytes the host already holds, and their number.
pub(crate) fn hold(bytes: &[u8]) -> u32 {
    fake(|fake| {
        let number = fake.next;
        fake.next += 1;
        fake.payloads.insert(number, bytes.to_vec());
        number
    })
}

pub(crate) fn install_fake() {
    fake(|fake| *fake = Fake::default());
    install_held_host(&FakeHost);
    install_held_http_host(&FakeHost);
    install_held_archive_host(&FakeHost);
}

pub(crate) fn ready<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("the test host answers at once"),
    }
}

fn answer(status: u16, headers: &[(&str, &str)], body: &[u8]) {
    let answer = HostHttpResponse {
        status,
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        body: hold(body),
        length: body.len() as u64,
    };
    fake(|fake| fake.answers.push(Ok(answer)));
}

fn bytes(count: usize) -> Vec<u8> {
    (0..count).map(|index| (index * 167 % 251) as u8).collect()
}

#[test]
fn a_dropped_payload_is_released_and_a_replied_one_is_not() {
    install_fake();
    let dropped = HeldPayload::from_bytes(b"one").unwrap();
    let replied = HeldPayload::from_bytes(b"two").unwrap();
    drop(dropped);
    assert_eq!(replied.into_reply(), 1);
    fake(|fake| {
        assert_eq!(fake.released, [0]);
        assert_eq!(fake.payloads, BTreeMap::from([(1, b"two".to_vec())]));
    });
}

#[test]
fn a_large_payload_is_written_in_pieces_of_at_most_a_mebibyte() {
    install_fake();
    let content = bytes(2 * 1024 * 1024 + 5);
    let payload = HeldPayload::from_bytes(&content).unwrap();
    assert_eq!(payload.len(), 2_097_157);
    fake(|fake| {
        assert_eq!(fake.appended, [1_048_576, 1_048_576, 5]);
        assert!(fake.payloads[&0] == content);
    });
}

#[test]
fn a_refused_write_releases_what_was_written() {
    install_fake();
    fake(|fake| fake.limit = Some(4));
    assert_eq!(
        HeldPayload::from_bytes(b"12345").unwrap_err(),
        HeldError::TooLarge(4)
    );
    fake(|fake| assert_eq!(fake.released, [0]));
}

#[test]
fn a_payload_is_read_whole_through_short_reads() {
    install_fake();
    let content = bytes(1000);
    let payload = HeldPayload::from_request(hold(&content)).unwrap();
    fake(|fake| fake.read_at_most = Some(300));

    let pieces: Vec<_> = payload.chunks().map(|piece| piece.unwrap().len()).collect();
    assert_eq!(pieces, [300, 300, 300, 100]);
    assert!(payload.read_all(1000).unwrap() == content);
    let mut streamed = Vec::new();
    payload.reader().read_to_end(&mut streamed).unwrap();
    assert!(streamed == content);
    assert_eq!(payload.read(0, 700).unwrap(), content[..700]);
    assert_eq!(payload.read(998, 10).unwrap(), content[998..]);
    assert_eq!(payload.read(1000, 10).unwrap(), b"");
}

#[test]
fn a_stream_yields_lines_that_cross_pieces() {
    install_fake();
    let payload = HeldPayload::from_request(hold(b"tt1\ntt22\ntt333")).unwrap();
    fake(|fake| fake.read_at_most = Some(5));
    let lines: Vec<_> = payload.reader().lines().map(Result::unwrap).collect();
    assert_eq!(lines, ["tt1", "tt22", "tt333"]);
}

#[test]
fn a_read_over_the_limit_reads_nothing() {
    install_fake();
    let payload = HeldPayload::from_request(hold(b"12345")).unwrap();
    assert_eq!(payload.read_all(4), Err(HeldError::TooLarge(4)));
    assert_eq!(payload.read_all(5).unwrap(), b"12345");
}

#[test]
fn a_host_that_returns_too_little_is_an_error_once() {
    install_fake();
    let number = hold(b"12345");
    let payload = HeldPayload::from_request(number).unwrap();
    fake(|fake| fake.payloads.insert(number, b"12".to_vec()));
    let pieces: Vec<_> = payload.chunks().collect();
    assert_eq!(pieces, [Ok(b"12".to_vec()), Err(HeldError::Incomplete)]);
}

#[test]
fn an_unknown_number_is_refused() {
    install_fake();
    assert_eq!(
        HeldPayload::from_request(7).unwrap_err(),
        HeldError::UnknownPayload
    );
}

#[test]
fn small_writes_are_gathered_and_large_ones_pass_through() {
    install_fake();
    let mut writer = HeldWriter::new().unwrap();
    writer.write_all(b"ab").unwrap();
    writer.push(b"cd").unwrap();
    let large = bytes(CHUNK_BYTES + 1);
    writer.push(&large).unwrap();
    writer.push(b"ef").unwrap();
    let payload = writer.finish().unwrap();
    assert_eq!(payload.len(), 262_151);
    fake(|fake| {
        assert_eq!(fake.appended, [4, 262_145, 2]);
        assert!(fake.payloads[&0] == [b"abcd", &large[..], b"ef"].concat());
    });
}

#[test]
fn an_unfinished_writer_is_released() {
    install_fake();
    let mut writer = HeldWriter::new().unwrap();
    writer.push(b"ab").unwrap();
    writer.flush().unwrap();
    drop(writer);
    fake(|fake| assert_eq!(fake.released, [0]));
}

#[test]
fn a_request_names_its_payloads_and_leaves_the_answer_on_the_host() {
    install_fake();
    let image = HeldPayload::from_bytes(b"image").unwrap();
    let text = HeldPayload::from_bytes(b"text").unwrap();
    answer(
        200,
        &[("Set-Cookie", "a=1"), ("set-cookie", "b=2")],
        b"answer",
    );
    let request = HttpRequest::new("https://service.invalid/send")
        .with_method("POST")
        .with_header("x-token", "abc");
    let body = HeldBody::new()
        .bytes("--b\r\n")
        .payload(&image)
        .bytes("")
        .payload_base64(&text);
    let response = ready(http(&request, body, Some(100))).unwrap();

    assert_eq!(response.status, 200);
    assert_eq!(
        response.field_values("SET-COOKIE").collect::<Vec<_>>(),
        ["a=1", "b=2"]
    );
    assert_eq!(response.body.read_all(100).unwrap(), b"answer");
    fake(|fake| {
        let sent = &fake.sent[0];
        assert_eq!(sent.method, "POST");
        assert_eq!(sent.url, "https://service.invalid/send");
        assert_eq!(sent.headers, [("x-token".to_string(), "abc".to_string())]);
        assert_eq!(sent.max_response_bytes, Some(100));
        assert!(
            sent.body
                == [
                    HostPart::Bytes(b"--b\r\n".to_vec()),
                    HostPart::Payload(0),
                    HostPart::PayloadBase64(1),
                ]
        );
    });
}

#[test]
fn a_json_body_takes_the_payload_at_the_placeholder() {
    install_fake();
    let image = HeldPayload::from_bytes(b"image").unwrap();
    answer(204, &[], b"");
    let body = HeldBody::new()
        .json(
            &("scryer:payload-base64:0", JSON_PLACEHOLDER, "a \"b\""),
            &image,
        )
        .unwrap();
    ready(http(
        &HttpRequest::new("https://service.invalid/"),
        body,
        None,
    ))
    .unwrap();
    fake(|fake| {
        let sent = &fake.sent[0];
        assert_eq!(sent.method, "GET");
        assert!(
            sent.body
                == [
                    HostPart::Bytes(br#"["scryer:payload-base64:0",""#.to_vec()),
                    HostPart::PayloadBase64(0),
                    HostPart::Bytes(br#"","a \"b\""]"#.to_vec()),
                ]
        );
    });
}

#[test]
fn a_refused_status_releases_the_body_and_keeps_the_delay() {
    install_fake();
    answer(429, &[("Retry-After", "9")], b"slow down");
    let request = HttpRequest::new("https://service.invalid/");
    let error = ready(http(&request, HeldBody::new(), None))
        .unwrap()
        .error_for_status()
        .unwrap_err();
    let status = error
        .downcast_ref::<crate::error::HttpStatusError>()
        .unwrap();
    assert_eq!((status.status, status.retry_after_seconds), (429, Some(9)));
    fake(|fake| assert_eq!(fake.released, [0]));
}

#[test]
fn a_typed_refusal_reaches_the_plugin() {
    install_fake();
    fake(|fake| fake.answers.push(Err(HeldHttpError::Timeout)));
    let request = HttpRequest::new("https://service.invalid/");
    assert_eq!(
        ready(http(&request, HeldBody::new(), None)).unwrap_err(),
        HeldHttpError::Timeout
    );
}

#[test]
fn an_archive_is_opened_on_the_host() {
    install_fake();
    let archive = HeldPayload::from_bytes(b"zip").unwrap();
    let file = HostExtractedFile {
        path: "Example/one.srt".into(),
        content: hold(b"1\n"),
        length: 2,
    };
    fake(|fake| fake.files.push(Ok(vec![file])));
    let options = ExtractOptions {
        password: Some("pw"),
        ..ExtractOptions::new(ArchivePluginFormat::SevenZip)
    };
    let files = ready(extract(&archive, options)).unwrap();
    assert_eq!(files[0].path, "Example/one.srt");
    assert_eq!(files[0].content.read_all(10).unwrap(), b"1\n");
    drop(files);
    fake(|fake| {
        assert!(
            fake.opened
                == [HostExtractRequest {
                    archive: 0,
                    format: ArchivePluginFormat::SevenZip,
                    filename: None,
                    password: Some("pw".into()),
                }]
        );
        assert_eq!(fake.released, [1]);
        fake.files.push(Err(ExtractError::PasswordInvalid));
    });
    assert_eq!(
        ready(extract(&archive, options)).unwrap_err(),
        ExtractError::PasswordInvalid
    );
}

/// Debug text of a reply or a response is logged.
#[test]
fn debug_text_names_no_content_and_no_header() {
    install_fake();
    answer(200, &[("Set-Cookie", "secret")], b"secret");
    let request = HttpRequest::new("https://service.invalid/");
    let response = ready(http(&request, HeldBody::new(), None)).unwrap();
    assert_eq!(
        format!("{response:?}"),
        "HeldResponse { status: 200, body: HeldPayload { length: 6, .. }, .. }"
    );
    let mut writer = HeldWriter::new().unwrap();
    writer.push(b"secret").unwrap();
    assert_eq!(
        format!("{writer:?}"),
        "HeldWriter { written: 0, pending: 6 }"
    );
}
