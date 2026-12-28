//! The payload interfaces of the worlds that leave files on the host.
//!
//! The files are in the [`HeldStore`] of the context, which refuses everything
//! until an operation that has them opens it. Requests and archives go to the
//! same responder as every other host call.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use scryer_plugin_sdk::host::{
    PluginArchiveExtractRequest, PluginHostRequest, PluginHostResponse, PluginHttpRequest,
};
use scryer_plugin_sdk::{PluginErrorCode, PluginResult};
use wasmtime::component::{Accessor, HasSelf, Linker};

use crate::held_store::StoreRefusal;
use crate::{Ctx, HostResponder};

mod held_world {
    wasmtime::component::bindgen!({
        world: "scryer:payload/held-payloads@1.0.0",
        path: "../scryer-plugin-pdk/wit/payload-v1.0.0",
        imports: { default: async },
    });
}

pub use held_world::scryer::payload::{archive, held};

/// The interface every such world imports.
#[cfg(any(feature = "notification", feature = "subtitle", test))]
pub(crate) const HELD: &str = "scryer:payload/held@1.0.0";
#[cfg(any(feature = "subtitle", test))]
pub(crate) const ARCHIVE: &str = "scryer:payload/archive@1.0.0";

/// The most one `read` answers with.
const MAX_READ_BYTES: usize = 1024 * 1024;

impl From<StoreRefusal> for held::PayloadError {
    fn from(refusal: StoreRefusal) -> Self {
        match refusal {
            StoreRefusal::NotAvailable => Self::NotAvailable,
            StoreRefusal::UnknownFile => Self::UnknownPayload,
            StoreRefusal::ReadOnly => Self::ReadOnly,
        }
    }
}

impl<R: HostResponder> held::Host for Ctx<R> {
    async fn length(&mut self, payload: u32) -> Result<u64, held::PayloadError> {
        Ok(self.held.content(payload)?.len() as u64)
    }

    async fn read(
        &mut self,
        payload: u32,
        offset: u64,
        length: u32,
    ) -> Result<Vec<u8>, held::PayloadError> {
        let content = self.held.content(payload)?;
        let rest = usize::try_from(offset)
            .ok()
            .and_then(|offset| content.get(offset..))
            .unwrap_or_default();
        let wanted = rest.len().min(length as usize).min(MAX_READ_BYTES);
        // Less than was asked for, which the contract allows and is not the end.
        Ok(rest[..wanted.div_ceil(2)].to_vec())
    }

    async fn create(&mut self) -> Result<u32, held::PayloadError> {
        Ok(self.held.create()?)
    }

    async fn append(&mut self, payload: u32, bytes: Vec<u8>) -> Result<(), held::PayloadError> {
        Ok(self.held.append(payload, &bytes)?)
    }

    async fn release(&mut self, payload: u32) {
        self.held.release(payload);
    }
}

impl<R: HostResponder> Ctx<R> {
    fn send_held(
        &mut self,
        request: held::HttpRequest,
    ) -> Result<held::HttpResponse, held::HttpError> {
        let refused = |refusal: StoreRefusal| held::HttpError::Payload(refusal.into());
        let mut named = Vec::new();
        let mut body = Vec::new();
        for part in request.body {
            let number = match &part {
                held::Part::Bytes(bytes) => {
                    body.extend_from_slice(bytes);
                    continue;
                }
                held::Part::Payload(number) | held::Part::PayloadBase64(number) => *number,
            };
            if named.contains(&number) {
                return Err(held::HttpError::RepeatedPayload);
            }
            named.push(number);
            let content = self.held.content(number).map_err(refused)?;
            if matches!(part, held::Part::PayloadBase64(_)) {
                body.extend_from_slice(STANDARD.encode(content).as_bytes());
            } else {
                body.extend_from_slice(content);
            }
        }
        let sent = PluginHttpRequest {
            url: request.url,
            method: Some(request.method),
            headers: request
                .headers
                .into_iter()
                .map(|header| (header.name, header.value))
                .collect(),
            body,
        };
        let response = match self.dispatch(PluginHostRequest::Http(sent)) {
            Ok(PluginHostResponse::Http(PluginResult::Ok(response))) => response,
            Ok(PluginHostResponse::Http(PluginResult::Err(_))) => {
                return Err(held::HttpError::ForbiddenOrigin);
            }
            Ok(_) | Err(_) => return Err(held::HttpError::Transport),
        };
        let length = response.body.len() as u64;
        if let Some(limit) = request.max_response_bytes
            && length > limit
        {
            return Err(held::HttpError::ResponseTooLarge(limit));
        }
        Ok(held::HttpResponse {
            status: response.status,
            headers: response
                .headers
                .into_iter()
                .map(|(name, value)| held::Header { name, value })
                .collect(),
            body: self.held.supply(response.body).map_err(refused)?,
            length,
        })
    }

    fn extract_held(
        &mut self,
        request: archive::ExtractRequest,
    ) -> Result<Vec<archive::ExtractedFile>, archive::ExtractError> {
        let refused = |refusal: StoreRefusal| archive::ExtractError::Payload(refusal.into());
        let content = self.held.content(request.archive).map_err(refused)?;
        let extract = PluginHostRequest::ArchiveExtract(PluginArchiveExtractRequest {
            content: content.to_vec(),
            format: match request.format {
                archive::Format::Rar => "rar",
                archive::Format::Zip => "zip",
                archive::Format::SevenZip => "7z",
                archive::Format::Xz => "xz",
            }
            .to_string(),
            filename: request.filename,
            password: request.password,
        });
        let files = match self.dispatch(extract) {
            Ok(PluginHostResponse::ArchiveExtract(PluginResult::Ok(response))) => response.files,
            Ok(PluginHostResponse::ArchiveExtract(PluginResult::Err(error)))
                if error.code == PluginErrorCode::Unsupported =>
            {
                return Err(archive::ExtractError::Unsupported);
            }
            Ok(PluginHostResponse::ArchiveExtract(PluginResult::Err(_))) => {
                return Err(archive::ExtractError::Refused);
            }
            Ok(_) | Err(_) => return Err(archive::ExtractError::Failed),
        };
        files
            .into_iter()
            .map(|file| {
                let length = file.content.len() as u64;
                Ok(archive::ExtractedFile {
                    path: file.relative_path,
                    content: self.held.supply(file.content).map_err(refused)?,
                    length,
                })
            })
            .collect()
    }
}

impl<R: HostResponder> held::HostWithStore<Ctx<R>> for HasSelf<Ctx<R>> {
    async fn http(
        accessor: &Accessor<Ctx<R>, Self>,
        request: held::HttpRequest,
    ) -> Result<held::HttpResponse, held::HttpError> {
        accessor.with(|mut access| access.get().send_held(request))
    }
}

impl<R: HostResponder> archive::Host for Ctx<R> {}

impl<R: HostResponder> archive::HostWithStore<Ctx<R>> for HasSelf<Ctx<R>> {
    async fn extract(
        accessor: &Accessor<Ctx<R>, Self>,
        request: archive::ExtractRequest,
    ) -> Result<Vec<archive::ExtractedFile>, archive::ExtractError> {
        accessor.with(|mut access| access.get().extract_held(request))
    }
}

pub(crate) fn add_to_linker<R: HostResponder>(linker: &mut Linker<Ctx<R>>) {
    held::add_to_linker::<Ctx<R>, HasSelf<Ctx<R>>>(linker, |ctx| ctx)
        .expect("register the held payloads");
    archive::add_to_linker::<Ctx<R>, HasSelf<Ctx<R>>>(linker, |ctx| ctx)
        .expect("register the payload archives");
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    use crate::WasiTarget;

    /// A component of a contract that holds payloads on the host, built the way
    /// a plugin is. Needs the target of the default [`WasiTarget`].
    pub(crate) fn held_world(example: &str) -> PathBuf {
        static BUILT: OnceLock<PathBuf> = OnceLock::new();
        BUILT
            .get_or_init(|| {
                let fixture =
                    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/held_worlds");
                let target = fixture.join("target");
                let wasi = WasiTarget::default().as_str();
                let status = Command::new(env!("CARGO"))
                    .args(["build", "--locked", "--release", "--examples"])
                    .args(["--target", wasi, "--manifest-path"])
                    .arg(fixture.join("Cargo.toml"))
                    .arg("--target-dir")
                    .arg(&target)
                    .status()
                    .expect("cargo runs");
                assert!(status.success(), "the example components do not build");
                target.join(wasi).join("release/examples")
            })
            .join(format!("{example}.wasm"))
    }
}
