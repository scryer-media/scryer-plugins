//! The payload interfaces of the worlds that leave files on the host. The
//! scripted host holds none, and answers what the contract has for that:
//! `not-available`. A plugin has to turn it into an answer of its own.

use wasmtime::component::{Accessor, HasSelf, Linker};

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
#[cfg(any(feature = "notification", test))]
pub(crate) const HELD: &str = "scryer:payload/held@1.0.0";

impl<R: HostResponder> held::Host for Ctx<R> {
    async fn length(&mut self, _payload: u32) -> Result<u64, held::PayloadError> {
        Err(held::PayloadError::NotAvailable)
    }

    async fn read(
        &mut self,
        _payload: u32,
        _offset: u64,
        _length: u32,
    ) -> Result<Vec<u8>, held::PayloadError> {
        Err(held::PayloadError::NotAvailable)
    }

    async fn create(&mut self) -> Result<u32, held::PayloadError> {
        Err(held::PayloadError::NotAvailable)
    }

    async fn append(&mut self, _payload: u32, _bytes: Vec<u8>) -> Result<(), held::PayloadError> {
        Err(held::PayloadError::NotAvailable)
    }

    async fn release(&mut self, _payload: u32) {}
}

impl<R: HostResponder> held::HostWithStore<Ctx<R>> for HasSelf<Ctx<R>> {
    async fn http(
        _accessor: &Accessor<Ctx<R>, Self>,
        _request: held::HttpRequest,
    ) -> Result<held::HttpResponse, held::HttpError> {
        Err(held::HttpError::Payload(held::PayloadError::NotAvailable))
    }
}

impl<R: HostResponder> archive::Host for Ctx<R> {}

impl<R: HostResponder> archive::HostWithStore<Ctx<R>> for HasSelf<Ctx<R>> {
    async fn extract(
        _accessor: &Accessor<Ctx<R>, Self>,
        _request: archive::ExtractRequest,
    ) -> Result<Vec<archive::ExtractedFile>, archive::ExtractError> {
        Err(archive::ExtractError::Payload(
            held::PayloadError::NotAvailable,
        ))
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

    /// A component of a contract that holds payloads on the host, built the way
    /// a plugin is. Needs the `wasm32-wasip2` target.
    pub(crate) fn held_world(example: &str) -> PathBuf {
        static BUILT: OnceLock<PathBuf> = OnceLock::new();
        BUILT
            .get_or_init(|| {
                let fixture =
                    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/held_worlds");
                let target = fixture.join("target");
                let status = Command::new(env!("CARGO"))
                    .args(["build", "--locked", "--release", "--examples"])
                    .args(["--target", "wasm32-wasip2", "--manifest-path"])
                    .arg(fixture.join("Cargo.toml"))
                    .arg("--target-dir")
                    .arg(&target)
                    .status()
                    .expect("cargo runs");
                assert!(status.success(), "the example components do not build");
                target.join("wasm32-wasip2/release/examples")
            })
            .join(format!("{example}.wasm"))
    }
}
