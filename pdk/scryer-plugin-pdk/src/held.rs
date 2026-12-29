//! Content that stays on the host while the plugin works on it.
//!
//! A torrent, an NZB, a subtitle or an image does not have to cross into the
//! plugin and back. The host holds it and a [`HeldPayload`] names it:
//!
//! * [`http`] leaves the response body on the host.
//! * [`HeldPayload::read`], [`chunks`](HeldPayload::chunks) and
//!   [`reader`](HeldPayload::reader) fetch what the plugin needs of it.
//! * [`HeldBody`] sends it on as part of a request body.
//! * [`extract`] opens an archive and leaves its files on the host.
//! * [`HeldWriter`] and [`HeldPayload::from_bytes`] hold what the plugin made.
//! * [`HeldPayload::into_reply`] is the number a reply names in place of the
//!   bytes.
//!
//! ```
//! use scryer_plugin_pdk::held::{self, HeldBody, HeldPayload};
//! use scryer_plugin_pdk::{FnResult, HttpRequest};
//!
//! /// The number for the `held_content` of a subtitle reply.
//! async fn fetch(url: &str) -> FnResult<u32> {
//!     let response = held::http(&HttpRequest::new(url), HeldBody::new(), None)
//!         .await?
//!         .error_for_status()?;
//!     Ok(response.body.into_reply())
//! }
//! # let _ = fetch;
//! ```
//!
//! # Which plugins have it
//!
//! The entry macros of the worlds that import `scryer:payload/held@1.0.0`
//! install it: [`scryer_indexer_v1_2_component_main!`],
//! [`scryer_indexer_v1_3_component_main!`],
//! [`scryer_subtitle_v1_2_component_main!`],
//! [`scryer_list_v1_1_component_main!`],
//! [`scryer_notification_v1_1_component_main!`],
//! [`scryer_archive_v1_2_component_main!`] and
//! [`scryer_archive_v1_3_component_main!`]. Each also declares
//! `host_held_payload` in the descriptor and keeps the import in the artifact
//! whether or not the plugin uses it, because the host refuses a component
//! whose descriptor and imports disagree.
//!
//! In every other plugin, and in a native test that installs no host, each call
//! answers [`HeldError::NotAvailable`] and the artifact has no such import. A
//! crate shared between both kinds of plugin asks [`available`] first.
//!
//! The host serves payloads only in the operations that take them: `grab` and
//! `checkCaptcha` of an indexer, `download`, `generate` and `cleanup` of a
//! subtitle provider, `fetch` of a list and `send` of a notification. An
//! archive extractor works on files, so none of its operations has them.
//!
//! [`scryer_indexer_v1_2_component_main!`]: crate::scryer_indexer_v1_2_component_main
//! [`scryer_indexer_v1_3_component_main!`]: crate::scryer_indexer_v1_3_component_main
//! [`scryer_subtitle_v1_2_component_main!`]: crate::scryer_subtitle_v1_2_component_main
//! [`scryer_list_v1_1_component_main!`]: crate::scryer_list_v1_1_component_main
//! [`scryer_notification_v1_1_component_main!`]: crate::scryer_notification_v1_1_component_main
//! [`scryer_archive_v1_2_component_main!`]: crate::scryer_archive_v1_2_component_main
//! [`scryer_archive_v1_3_component_main!`]: crate::scryer_archive_v1_3_component_main

use std::fmt;
use std::future::Future;
use std::io::{self, BufRead, Read, Write};
use std::pin::Pin;
use std::sync::{PoisonError, RwLock};

use crate::{ArchivePluginFormat, FnResult, HttpRequest, JsonError};

pub use crate::payload::{JSON_PLACEHOLDER, JsonPlaceholder, MAX_READ_BYTES};

pub(crate) mod imports {
    wit_bindgen::generate!({
        world: "scryer:payload/held-payloads@1.0.0",
        path: "wit/payload-v1.0.0",
        generate_all,
    });
}

use self::imports::scryer::payload::{archive as wit_archive, held as wit_held};

/// The size of the pieces [`HeldPayload::chunks`] yields and of the buffers of
/// [`HeldReader`] and [`HeldWriter`].
const CHUNK_BYTES: usize = 256 * 1024;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why a payload could not be held, read or written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldError {
    /// This plugin or this operation has no held payloads.
    NotAvailable,
    /// The host has no payload with this number.
    UnknownPayload,
    /// The payload was sent, or the host supplied it, so it cannot be written.
    ReadOnly,
    /// More bytes than this limit: the host's for all payloads of the
    /// operation, or the one given to [`HeldPayload::read_all`].
    TooLarge(u64),
    /// Too many payloads at once. Drop the ones no longer needed.
    TooMany,
    /// The host returned less of the payload than it announced.
    Incomplete,
}

impl fmt::Display for HeldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAvailable => f.write_str("the host holds no payloads for this operation"),
            Self::UnknownPayload => f.write_str("the host does not know this payload"),
            Self::ReadOnly => f.write_str("the payload can no longer be written"),
            Self::TooLarge(limit) => write!(f, "the payload exceeds the limit of {limit} bytes"),
            Self::TooMany => f.write_str("too many payloads are held at once"),
            Self::Incomplete => f.write_str("the host returned an incomplete payload"),
        }
    }
}

impl std::error::Error for HeldError {}

/// For [`HeldReader`] and [`HeldWriter`]. The PDK's error classification finds
/// the [`HeldError`] inside.
impl From<HeldError> for io::Error {
    fn from(error: HeldError) -> Self {
        Self::other(error)
    }
}

impl From<wit_held::PayloadError> for HeldError {
    fn from(error: wit_held::PayloadError) -> Self {
        match error {
            wit_held::PayloadError::NotAvailable => Self::NotAvailable,
            wit_held::PayloadError::UnknownPayload => Self::UnknownPayload,
            wit_held::PayloadError::ReadOnly => Self::ReadOnly,
            wit_held::PayloadError::TooLarge(limit) => Self::TooLarge(limit),
            wit_held::PayloadError::TooMany => Self::TooMany,
        }
    }
}

/// Why [`http`] returned no response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldHttpError {
    /// A part of the body or the response could not be held.
    Payload(HeldError),
    /// The body names one payload more than once.
    RepeatedPayload,
    /// The URL, the headers and the plugin's own bytes together are too large.
    /// Payloads do not count towards this.
    RequestTooLarge { size: u64, limit: u64 },
    /// The response body exceeds this many bytes.
    ResponseTooLarge(u64),
    /// The method, the URL or a header is not valid.
    InvalidRequest,
    /// The plugin may not reach this host.
    ForbiddenOrigin,
    /// The operator's proxy for this traffic cannot carry the request now.
    RouteUnavailable,
    /// The server redirected too often or to an invalid address.
    RedirectFailed,
    /// The operation's time is used up.
    Timeout,
    /// The host stopped the operation.
    Cancelled,
    /// A request limit the operator set for this service is reached.
    QuotaRefused,
    /// Too many requests are in flight.
    Capacity,
    /// No response came back.
    Transport,
}

impl fmt::Display for HeldHttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Payload(error) => return error.fmt(f),
            Self::RequestTooLarge { size, limit } => {
                return write!(
                    f,
                    "the request takes {size} bytes besides its payloads, over the limit of {limit}"
                );
            }
            Self::ResponseTooLarge(limit) => {
                return write!(f, "the response exceeds the limit of {limit} bytes");
            }
            Self::RepeatedPayload => "the request body names a payload more than once",
            Self::InvalidRequest => "host rejected the HTTP request",
            Self::ForbiddenOrigin => "host denied the HTTP origin",
            Self::RouteUnavailable => "the proxy for this request is unavailable",
            Self::RedirectFailed => "the redirects of the HTTP request failed",
            Self::Timeout => "host HTTP request timed out",
            Self::Cancelled => "host HTTP request was cancelled",
            Self::QuotaRefused => "the request limit for this service is reached",
            Self::Capacity => "host HTTP capacity is exhausted",
            Self::Transport => "host HTTP transport failed",
        })
    }
}

impl std::error::Error for HeldHttpError {}

impl From<HeldError> for HeldHttpError {
    fn from(error: HeldError) -> Self {
        Self::Payload(error)
    }
}

impl From<wit_held::HttpError> for HeldHttpError {
    fn from(error: wit_held::HttpError) -> Self {
        match error {
            wit_held::HttpError::Payload(error) => Self::Payload(error.into()),
            wit_held::HttpError::RepeatedPayload => Self::RepeatedPayload,
            wit_held::HttpError::RequestTooLarge(refusal) => Self::RequestTooLarge {
                size: refusal.size,
                limit: refusal.limit,
            },
            wit_held::HttpError::ResponseTooLarge(limit) => Self::ResponseTooLarge(limit),
            wit_held::HttpError::InvalidRequest => Self::InvalidRequest,
            wit_held::HttpError::ForbiddenOrigin => Self::ForbiddenOrigin,
            wit_held::HttpError::RouteUnavailable => Self::RouteUnavailable,
            wit_held::HttpError::RedirectFailed => Self::RedirectFailed,
            wit_held::HttpError::Timeout => Self::Timeout,
            wit_held::HttpError::Cancelled => Self::Cancelled,
            wit_held::HttpError::QuotaRefused => Self::QuotaRefused,
            wit_held::HttpError::Capacity => Self::Capacity,
            wit_held::HttpError::Transport => Self::Transport,
        }
    }
}

/// Why [`extract`] returned no files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtractError {
    /// The archive or an extracted file could not be held.
    Payload(HeldError),
    /// The archive has more than this many files.
    TooManyFiles(u32),
    /// No installed extractor handles this archive.
    Unsupported,
    PasswordRequired,
    PasswordInvalid,
    /// The extractor refused the archive; it will refuse it again.
    Refused,
    /// The extraction did not finish. It may on another attempt.
    Failed,
}

impl fmt::Display for ExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Payload(error) => return error.fmt(f),
            Self::TooManyFiles(limit) => {
                return write!(f, "the archive has more than {limit} files");
            }
            Self::Unsupported => "no installed extractor handles the archive",
            Self::PasswordRequired => "the archive needs a password",
            Self::PasswordInvalid => "the password of the archive is wrong",
            Self::Refused => "the extractor refused the archive",
            Self::Failed => "the extraction did not finish",
        })
    }
}

impl std::error::Error for ExtractError {}

impl From<HeldError> for ExtractError {
    fn from(error: HeldError) -> Self {
        Self::Payload(error)
    }
}

impl From<wit_archive::ExtractError> for ExtractError {
    fn from(error: wit_archive::ExtractError) -> Self {
        match error {
            wit_archive::ExtractError::Payload(error) => Self::Payload(error.into()),
            wit_archive::ExtractError::TooManyFiles(limit) => Self::TooManyFiles(limit),
            wit_archive::ExtractError::Unsupported => Self::Unsupported,
            wit_archive::ExtractError::PasswordRequired => Self::PasswordRequired,
            wit_archive::ExtractError::PasswordInvalid => Self::PasswordInvalid,
            wit_archive::ExtractError::Refused => Self::Refused,
            wit_archive::ExtractError::Failed => Self::Failed,
        }
    }
}

// ---------------------------------------------------------------------------
// The host behind the calls
// ---------------------------------------------------------------------------

/// The payload functions of `scryer:payload/held@1.0.0`, `http` aside.
///
/// Plugins use [`HeldPayload`] and [`HeldWriter`]. A native test implements
/// this to stand in for the host.
pub trait HeldHost: Sync {
    fn length(&self, payload: u32) -> Result<u64, HeldError>;
    fn read(&self, payload: u32, offset: u64, length: u32) -> Result<Vec<u8>, HeldError>;
    fn create(&self) -> Result<u32, HeldError>;
    fn append(&self, payload: u32, bytes: &[u8]) -> Result<(), HeldError>;
    fn release(&self, payload: u32);
}

/// `http` of `scryer:payload/held@1.0.0`, behind [`http`].
pub trait HeldHttpHost: Sync {
    fn http(
        &self,
        request: HostHttpRequest,
    ) -> BoxFuture<'_, Result<HostHttpResponse, HeldHttpError>>;
}

/// `extract` of `scryer:payload/archive@1.0.0`, behind [`extract`].
pub trait HeldArchiveHost: Sync {
    fn extract(
        &self,
        request: HostExtractRequest,
    ) -> BoxFuture<'_, Result<Vec<HostExtractedFile>, ExtractError>>;
}

/// One request as [`HeldHttpHost`] receives it.
#[derive(Clone, PartialEq, Eq)]
pub struct HostHttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<HostPart>,
    pub max_response_bytes: Option<u64>,
}

/// One piece of a [`HostHttpRequest`]'s body.
#[derive(Clone, PartialEq, Eq)]
pub enum HostPart {
    Bytes(Vec<u8>),
    Payload(u32),
    PayloadBase64(u32),
}

/// The answer of [`HeldHttpHost`].
#[derive(Clone, PartialEq, Eq)]
pub struct HostHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: u32,
    pub length: u64,
}

/// One archive as [`HeldArchiveHost`] receives it.
#[derive(Clone, PartialEq, Eq)]
pub struct HostExtractRequest {
    pub archive: u32,
    pub format: ArchivePluginFormat,
    pub filename: Option<String>,
    pub password: Option<String>,
}

/// One file in the answer of [`HeldArchiveHost`].
#[derive(Clone, PartialEq, Eq)]
pub struct HostExtractedFile {
    pub path: String,
    pub content: u32,
    pub length: u64,
}

static HELD: RwLock<Option<&'static dyn HeldHost>> = RwLock::new(None);
static HTTP: RwLock<Option<&'static dyn HeldHttpHost>> = RwLock::new(None);
static ARCHIVE: RwLock<Option<&'static dyn HeldArchiveHost>> = RwLock::new(None);

fn install<T: ?Sized>(registry: &RwLock<Option<&'static T>>, host: &'static T) {
    *registry.write().unwrap_or_else(PoisonError::into_inner) = Some(host);
}

fn installed<T: ?Sized>(registry: &RwLock<Option<&'static T>>) -> Result<&'static T, HeldError> {
    (*registry.read().unwrap_or_else(PoisonError::into_inner)).ok_or(HeldError::NotAvailable)
}

/// Answer the payload functions with `host`, the last one installed.
pub fn install_held_host(host: &'static dyn HeldHost) {
    install(&HELD, host);
}

/// Answer [`http`] with `host`, the last one installed.
pub fn install_held_http_host(host: &'static dyn HeldHttpHost) {
    install(&HTTP, host);
}

/// Answer [`extract`] with `host`, the last one installed.
pub fn install_held_archive_host(host: &'static dyn HeldArchiveHost) {
    install(&ARCHIVE, host);
}

/// Whether this plugin's world has held payloads. They may still be
/// [`NotAvailable`](HeldError::NotAvailable) in the operation at hand.
#[must_use]
pub fn available() -> bool {
    installed(&HELD).is_ok()
}

/// The imports of the plugin's world.
struct World;

impl HeldHost for World {
    fn length(&self, payload: u32) -> Result<u64, HeldError> {
        Ok(wit_held::length(payload)?)
    }

    fn read(&self, payload: u32, offset: u64, length: u32) -> Result<Vec<u8>, HeldError> {
        Ok(wit_held::read(payload, offset, length)?)
    }

    fn create(&self) -> Result<u32, HeldError> {
        Ok(wit_held::create()?)
    }

    fn append(&self, payload: u32, bytes: &[u8]) -> Result<(), HeldError> {
        Ok(wit_held::append(payload, bytes)?)
    }

    fn release(&self, payload: u32) {
        wit_held::release(payload);
    }
}

impl HeldHttpHost for World {
    fn http(
        &self,
        request: HostHttpRequest,
    ) -> BoxFuture<'_, Result<HostHttpResponse, HeldHttpError>> {
        Box::pin(async move {
            let response = wit_held::http(wit_held::HttpRequest {
                method: request.method,
                url: request.url,
                headers: request
                    .headers
                    .into_iter()
                    .map(|(name, value)| wit_held::Header { name, value })
                    .collect(),
                body: request
                    .body
                    .into_iter()
                    .map(|part| match part {
                        HostPart::Bytes(bytes) => wit_held::Part::Bytes(bytes),
                        HostPart::Payload(payload) => wit_held::Part::Payload(payload),
                        HostPart::PayloadBase64(payload) => wit_held::Part::PayloadBase64(payload),
                    })
                    .collect(),
                max_response_bytes: request.max_response_bytes,
            })
            .await?;
            Ok(HostHttpResponse {
                status: response.status,
                headers: response
                    .headers
                    .into_iter()
                    .map(|header| (header.name, header.value))
                    .collect(),
                body: response.body,
                length: response.length,
            })
        })
    }
}

impl HeldArchiveHost for World {
    fn extract(
        &self,
        request: HostExtractRequest,
    ) -> BoxFuture<'_, Result<Vec<HostExtractedFile>, ExtractError>> {
        Box::pin(async move {
            let files = wit_archive::extract(wit_archive::ExtractRequest {
                archive: request.archive,
                format: match request.format {
                    ArchivePluginFormat::Rar => wit_archive::Format::Rar,
                    ArchivePluginFormat::Zip => wit_archive::Format::Zip,
                    ArchivePluginFormat::SevenZip => wit_archive::Format::SevenZip,
                    ArchivePluginFormat::Xz => wit_archive::Format::Xz,
                },
                filename: request.filename,
                password: request.password,
            })
            .await?;
            Ok(files
                .into_iter()
                .map(|file| HostExtractedFile {
                    path: file.path,
                    content: file.content,
                    length: file.length,
                })
                .collect())
        })
    }
}

static WORLD: World = World;

/// Install the payload imports of a world that has them, and keep them in the
/// artifact. Only the entry macros of those worlds call this.
///
/// The host refuses a component that declares `host_held_payload` without
/// importing the interface. The compiler removes an import nothing can reach,
/// and it can tell that a plugin which only installs the host never calls it,
/// so the host is handed to [`black_box`](std::hint::black_box).
#[doc(hidden)]
pub fn install_world_payloads() {
    install_held_host(std::hint::black_box(&WORLD as &'static dyn HeldHost));
}

/// Install the `http` import. Only the entry macros call this.
#[doc(hidden)]
pub fn install_world_http() {
    install_held_http_host(&WORLD);
}

/// Install the `extract` import. Only the entry macros call this.
#[doc(hidden)]
pub fn install_world_archive() {
    install_held_archive_host(&WORLD);
}

// ---------------------------------------------------------------------------
// Payloads
// ---------------------------------------------------------------------------

/// Content the host holds for this operation.
///
/// Dropping it releases it on the host. [`into_reply`](Self::into_reply) gives
/// it to the reply instead.
pub struct HeldPayload {
    id: u32,
    length: u64,
}

/// Never the bytes: a torrent of a private tracker holds the user's passkey.
impl fmt::Debug for HeldPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeldPayload")
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}

impl Drop for HeldPayload {
    fn drop(&mut self) {
        if let Ok(host) = installed(&HELD) {
            host.release(self.id);
        }
    }
}

impl HeldPayload {
    /// The content a request names, such as the `held_content` of a subtitle
    /// cleanup.
    pub fn from_request(number: u32) -> Result<Self, HeldError> {
        let length = installed(&HELD)?.length(number)?;
        Ok(Self { id: number, length })
    }

    /// Hold `bytes` on the host.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, HeldError> {
        let mut payload = Self::create()?;
        payload.append(bytes)?;
        Ok(payload)
    }

    fn create() -> Result<Self, HeldError> {
        Ok(Self {
            id: installed(&HELD)?.create()?,
            length: 0,
        })
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), HeldError> {
        let host = installed(&HELD)?;
        for piece in bytes.chunks(MAX_READ_BYTES) {
            host.append(self.id, piece)?;
            self.length += piece.len() as u64;
        }
        Ok(())
    }

    /// The number for the reply: `held_body` of a grab, `held_content` of a
    /// subtitle. The host takes the content from there, so it is not released.
    #[must_use = "the content stays on the host only for a reply that names it"]
    pub fn into_reply(self) -> u32 {
        let id = self.id;
        std::mem::forget(self);
        id
    }

    pub(crate) fn number(&self) -> u32 {
        self.id
    }

    /// The size in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.length
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// `length` bytes from `offset`, and at most [`MAX_READ_BYTES`]. Fewer come
    /// back only where the content ends, however little the host returns at once.
    pub fn read(&self, offset: u64, length: usize) -> Result<Vec<u8>, HeldError> {
        let mut bytes = self.read_some(offset, length)?;
        let rest = usize::try_from(self.length.saturating_sub(offset)).unwrap_or(MAX_READ_BYTES);
        let wanted = length.min(MAX_READ_BYTES).min(rest);
        while bytes.len() < wanted {
            let more = self.read_some(offset + bytes.len() as u64, wanted - bytes.len())?;
            bytes.extend_from_slice(&more);
        }
        Ok(bytes)
    }

    /// What one read of the host returns: at least one byte, or none at the end.
    fn read_some(&self, offset: u64, length: usize) -> Result<Vec<u8>, HeldError> {
        let rest = self.length.saturating_sub(offset);
        let wanted = length
            .min(MAX_READ_BYTES)
            .min(usize::try_from(rest).unwrap_or(MAX_READ_BYTES));
        if wanted == 0 {
            return Ok(Vec::new());
        }
        let bytes = installed(&HELD)?.read(self.id, offset, wanted as u32)?;
        if bytes.is_empty() || bytes.len() > wanted {
            return Err(HeldError::Incomplete);
        }
        Ok(bytes)
    }

    /// The whole content, a piece at a time.
    pub fn chunks(&self) -> HeldChunks<'_> {
        HeldChunks {
            payload: self,
            next: 0,
        }
    }

    /// The whole content as a stream, for a parser that takes one.
    pub fn reader(&self) -> HeldReader<'_> {
        HeldReader {
            chunks: self.chunks(),
            piece: Vec::new(),
            used: 0,
        }
    }

    /// The whole content in the plugin's own memory, or
    /// [`HeldError::TooLarge`] when it exceeds `limit` bytes.
    pub fn read_all(&self, limit: usize) -> Result<Vec<u8>, HeldError> {
        let too_large = HeldError::TooLarge(limit as u64);
        let length = usize::try_from(self.length).map_err(|_| too_large)?;
        if length > limit {
            return Err(too_large);
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(|_| too_large)?;
        for piece in self.chunks() {
            bytes.extend_from_slice(&piece?);
        }
        Ok(bytes)
    }
}

/// The iterator of [`HeldPayload::chunks`]. It ends after the first error.
pub struct HeldChunks<'a> {
    payload: &'a HeldPayload,
    next: u64,
}

impl Iterator for HeldChunks<'_> {
    type Item = Result<Vec<u8>, HeldError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.payload.length {
            return None;
        }
        let piece = self.payload.read_some(self.next, CHUNK_BYTES);
        match &piece {
            Ok(bytes) => self.next += bytes.len() as u64,
            Err(_) => self.next = self.payload.length,
        }
        Some(piece)
    }
}

/// The stream of [`HeldPayload::reader`]. It holds one piece at a time.
///
/// A failure is an [`io::Error`] with the [`HeldError`] inside.
pub struct HeldReader<'a> {
    chunks: HeldChunks<'a>,
    piece: Vec<u8>,
    used: usize,
}

impl BufRead for HeldReader<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.used == self.piece.len() {
            // Freed first, so that two pieces are never held at once.
            self.piece = Vec::new();
            self.used = 0;
            if let Some(piece) = self.chunks.next() {
                self.piece = piece?;
            }
        }
        Ok(&self.piece[self.used..])
    }

    fn consume(&mut self, amount: usize) {
        self.used = self.used.saturating_add(amount).min(self.piece.len());
    }
}

impl Read for HeldReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let count = available.len().min(out.len());
        out[..count].copy_from_slice(&available[..count]);
        self.consume(count);
        Ok(count)
    }
}

/// Content the plugin writes to the host piece by piece.
///
/// Small writes are gathered, so markup can be written as it is made. Dropping
/// it before [`finish`](Self::finish) releases what was written.
pub struct HeldWriter {
    payload: HeldPayload,
    pending: Vec<u8>,
}

/// Never the bytes, as with [`HeldPayload`].
impl fmt::Debug for HeldWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeldWriter")
            .field("written", &self.payload.length)
            .field("pending", &self.pending.len())
            .finish()
    }
}

impl HeldWriter {
    pub fn new() -> Result<Self, HeldError> {
        Ok(Self {
            payload: HeldPayload::create()?,
            pending: Vec::new(),
        })
    }

    /// Add `bytes` at the end.
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), HeldError> {
        if self.pending.len() + bytes.len() > CHUNK_BYTES {
            self.send_pending()?;
        }
        if bytes.len() > CHUNK_BYTES {
            self.payload.append(bytes)
        } else {
            self.pending.extend_from_slice(bytes);
            Ok(())
        }
    }

    fn send_pending(&mut self) -> Result<(), HeldError> {
        self.payload.append(&self.pending)?;
        self.pending.clear();
        Ok(())
    }

    /// The written content.
    pub fn finish(mut self) -> Result<HeldPayload, HeldError> {
        self.send_pending()?;
        Ok(self.payload)
    }
}

/// A failure is an [`io::Error`] with the [`HeldError`] inside.
impl Write for HeldWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.push(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(self.send_pending()?)
    }
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

/// One piece of a [`HeldBody`].
#[derive(Clone)]
enum HeldPart<'a> {
    Bytes(Vec<u8>),
    Payload(&'a HeldPayload),
    PayloadBase64(&'a HeldPayload),
}

/// A request body of the plugin's own bytes and of payloads the host holds. The
/// parts are sent in order with nothing between them. Empty sends no body.
///
/// One body may name several payloads, each once.
#[derive(Clone, Default)]
pub struct HeldBody<'a> {
    parts: Vec<HeldPart<'a>>,
}

impl<'a> HeldBody<'a> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes around the payloads: a multipart boundary, a form field, markup.
    #[must_use]
    pub fn bytes(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            self.parts.push(HeldPart::Bytes(bytes));
        }
        self
    }

    /// A payload as it is.
    #[must_use]
    pub fn payload(mut self, payload: &'a HeldPayload) -> Self {
        self.parts.push(HeldPart::Payload(payload));
        self
    }

    /// A payload in base64: the standard alphabet, padded, no line breaks.
    #[must_use]
    pub fn payload_base64(mut self, payload: &'a HeldPayload) -> Self {
        self.parts.push(HeldPart::PayloadBase64(payload));
        self
    }

    /// `value` as JSON, with `payload` in base64 in place of
    /// [`JSON_PLACEHOLDER`].
    pub fn json<T: serde::Serialize + ?Sized>(
        self,
        value: &T,
        payload: &'a HeldPayload,
    ) -> Result<Self, JsonError> {
        let (pieces, rest) = crate::payload::around_placeholders(value)?;
        Ok(pieces
            .into_iter()
            .fold(self, |body, piece| {
                body.bytes(piece).payload_base64(payload)
            })
            .bytes(rest))
    }
}

/// A response whose body stayed on the host.
pub struct HeldResponse {
    pub status: u16,
    /// As the service sent them, repeats included.
    pub headers: Vec<(String, String)>,
    pub body: HeldPayload,
}

/// Never the header values: a cookie is a credential.
impl fmt::Debug for HeldResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeldResponse")
            .field("status", &self.status)
            .field("body", &self.body)
            .finish_non_exhaustive()
    }
}

impl HeldResponse {
    /// The first value of a header, its name compared without regard to case.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.field_values(name).next()
    }

    /// Every value of a header, its name compared without regard to case.
    pub fn field_values<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.headers.iter().filter_map(move |(field, value)| {
            field.eq_ignore_ascii_case(name).then_some(value.as_str())
        })
    }

    /// `Ok(self)` for a status below 400, else a
    /// [`HttpStatusError`](crate::error::HttpStatusError), as
    /// [`HttpResponse::error_for_status`](crate::HttpResponse::error_for_status)
    /// reports it. The body is released with the error; read
    /// [`body`](Self::body) first when the service explains itself there.
    pub fn error_for_status(self) -> FnResult<Self> {
        crate::error::check_http_status(self.status, self.header("retry-after"))?;
        Ok(self)
    }
}

/// Send `request` with `body` and leave the response body on the host.
///
/// `max_response_bytes` is the largest response wanted; the host's own bound
/// applies as well. `Content-Length` is the host's to set.
pub async fn http(
    request: &HttpRequest,
    body: HeldBody<'_>,
    max_response_bytes: Option<u64>,
) -> Result<HeldResponse, HeldHttpError> {
    let host = installed(&HTTP)?;
    let head = crate::host_api::http::head(request);
    let response = host
        .http(HostHttpRequest {
            method: head.method.unwrap_or_else(|| "GET".to_string()),
            url: head.url,
            headers: head.headers.into_iter().collect(),
            body: body
                .parts
                .into_iter()
                .map(|part| match part {
                    HeldPart::Bytes(bytes) => HostPart::Bytes(bytes),
                    HeldPart::Payload(payload) => HostPart::Payload(payload.id),
                    HeldPart::PayloadBase64(payload) => HostPart::PayloadBase64(payload.id),
                })
                .collect(),
            max_response_bytes,
        })
        .await?;
    Ok(HeldResponse {
        status: response.status,
        headers: response.headers,
        body: HeldPayload {
            id: response.body,
            length: response.length,
        },
    })
}

// ---------------------------------------------------------------------------
// Archives
// ---------------------------------------------------------------------------

/// How to open an archive with [`extract`].
#[derive(Clone, Copy)]
pub struct ExtractOptions<'a> {
    pub format: ArchivePluginFormat,
    /// The archive's name, for extractors that go by it.
    pub filename: Option<&'a str>,
    pub password: Option<&'a str>,
}

impl ExtractOptions<'_> {
    #[must_use]
    pub fn new(format: ArchivePluginFormat) -> Self {
        Self {
            format,
            filename: None,
            password: None,
        }
    }
}

/// One file of an archive, left on the host.
#[derive(Debug)]
pub struct ExtractedPayload {
    /// The path within the archive, with `/` between its parts.
    pub path: String,
    pub content: HeldPayload,
}

/// Extract every regular file of `archive`, ordered by path. The archive stays
/// held. Only subtitle providers have this.
///
/// Every file counts towards the bound on the operation's payloads until it is
/// dropped.
pub async fn extract(
    archive: &HeldPayload,
    options: ExtractOptions<'_>,
) -> Result<Vec<ExtractedPayload>, ExtractError> {
    let files = installed(&ARCHIVE)?
        .extract(HostExtractRequest {
            archive: archive.id,
            format: options.format,
            filename: options.filename.map(str::to_string),
            password: options.password.map(str::to_string),
        })
        .await?;
    Ok(files
        .into_iter()
        .map(|file| ExtractedPayload {
            path: file.path,
            content: HeldPayload {
                id: file.content,
                length: file.length,
            },
        })
        .collect())
}

#[cfg(test)]
pub(crate) mod tests;
