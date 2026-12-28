//! Descriptor-only component runner used while packaging components.
//!
//! Every component family exposes the same synchronous `describe` operation, so
//! one runner serves them all: it registers every world's imports — the indexer
//! host interfaces, the archive extractor's crypto interface, and the shared
//! `scryer:host/services` door every remaining family uses — with deliberately
//! inert implementations, so descriptor extraction cannot perform network I/O,
//! decrypt anything, read configuration, or mutate state.

use std::fmt;

use anyhow::{Result, anyhow, bail};
use futures::executor::block_on;
use scryer_plugin_sdk::{PluginError, PluginErrorCode};
use wasmtime::component::{Access, Component, HasSelf, Linker, ResourceTable, StreamReader};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::PluginDescriptor;
use crate::catalog_compatibility::WasiTarget;
use crate::wasi_generation;

mod contract_v1_0 {
    wasmtime::component::bindgen!({
        world: "scryer:indexer/indexer-plugin@1.0.0",
        path: "../pdk/scryer-plugin-pdk/wit/indexer-v1.0.0",
    });
}

mod contract_v1_1 {
    wasmtime::component::bindgen!({
        world: "scryer:indexer/indexer-plugin@1.1.0",
        path: "../pdk/scryer-plugin-pdk/wit/indexer-v1.1.0",
    });
}

/// The indexer world whose search rows are a stream. `results` is the one
/// interface it adds to those bound elsewhere in this module.
mod contract_v1_3 {
    wasmtime::component::bindgen!({
        world: "scryer:indexer/indexer-plugin@1.3.0",
        path: ["../pdk/scryer-plugin-pdk/wit/payload-v1.0.0", "../pdk/scryer-plugin-pdk/wit/indexer-v1.1.0", "../pdk/scryer-plugin-pdk/wit/indexer-v1.3.0"],
        with: {
            "scryer:indexer/host@1.1.0": super::contract_v1_1::scryer::indexer::host,
            "scryer:payload/held@1.0.0": super::family::scryer::payload::held,
        },
        imports: { "scryer:indexer/results.accept-rows": store | trappable },
        // The host interface above is generated with this bound.
        require_store_data_send: true,
    });
}

/// The archive world. Only its `crypto` import matters here: `describe` has the
/// same `func() -> list<u8>` shape as the indexer worlds and is called through
/// the shared export lookup below.
mod archive_v1_0 {
    wasmtime::component::bindgen!({
        world: "scryer:archive/archive-extractor@1.0.0",
        path: "../pdk/scryer-plugin-pdk/wit/archive-v1.0.0",
    });
}

/// The archive world's 1.1 revision: the same `describe`, plus the catalog
/// `crc` import on `crypto`.
mod archive_v1_1 {
    wasmtime::component::bindgen!({
        world: "scryer:archive/archive-extractor@1.1.0",
        path: "../pdk/scryer-plugin-pdk/wit/archive-v1.1.0",
    });
}

// The archive worlds 1.2 and 1.3 need no bindings here. They import `crypto` of
// 1.1 and the payload interface, both registered below, and their `process`,
// `async` in 1.3, is never called.

/// The interfaces every other family reaches Scryer through.
///
/// Subtitles, download clients and notifications all import
/// `scryer:host/services@1.0.0`, and since `scryer:subtitle@1.1.0` a family
/// world may also import the typed `scryer:runtime/host@1.0.0`. The worlds that
/// leave files on the host import `scryer:payload/held@1.0.0`, the subtitle one
/// `scryer:payload/archive@1.0.0` too, and the indexer and archive worlds that
/// do so import the same `held`. Each is bound **once, per interface** below
/// rather than once per world. The subtitle world is generated here purely
/// because a WIT world is what `bindgen!` takes, and at 1.2.0 it imports all
/// four; nothing outside the `add_to_linker` calls names it.
///
/// `describe` is `func() -> list<u8>` in every world, so the runner still calls
/// it as one blocking step.
mod family {
    wasmtime::component::bindgen!({
        world: "scryer:subtitle/subtitle-provider@1.2.0",
        // The host packages first, so the family package's imports resolve
        // against them.
        path: ["../pdk/scryer-plugin-pdk/wit/host-v1.0.0", "../pdk/scryer-plugin-pdk/wit/runtime-v1.0.0", "../pdk/scryer-plugin-pdk/wit/payload-v1.0.0", "../pdk/scryer-plugin-pdk/wit/subtitle-v1.2.0"],
        imports: { default: async },
        exports: { default: async },
    });
}

/// The download client's own payload interface, of its 1.1 world.
mod download_client_v1_1 {
    wasmtime::component::bindgen!({
        world: "scryer:download-client/download-client@1.1.0",
        path: ["../pdk/scryer-plugin-pdk/wit/host-v1.0.0", "../pdk/scryer-plugin-pdk/wit/runtime-v1.0.0", "../pdk/scryer-plugin-pdk/wit/download-client-v1.1.0"],
        with: {
            "scryer:host/services@1.0.0": super::family::scryer::host::services,
            "scryer:runtime/host@1.0.0": super::family::scryer::runtime::host,
        },
        imports: { default: async },
        exports: { default: async },
    });
}

use self::contract_v1_0::scryer::indexer::host::{
    Host, HostWithStore, HttpRequest, HttpResponse, LogLevel, TransportError,
};

use self::contract_v1_3::scryer::indexer1_3_0::results as search_rows;
use self::download_client_v1_1::scryer::download_client::payload as add_payload;
use self::family::scryer::payload::{archive as payload_archive, held};

struct DescriptorCtx {
    table: ResourceTable,
    wasi: WasiCtx,
}

impl WasiView for DescriptorCtx {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl Host for DescriptorCtx {
    fn monotonic_now_ms(&mut self) -> u64 {
        0
    }

    fn operation_deadline_monotonic_ms(&mut self) -> u64 {
        0
    }

    fn wall_now_ms(&mut self) -> u64 {
        0
    }

    fn config_get(&mut self, _key: String) -> Option<String> {
        None
    }

    fn state_get(&mut self, _key: String) -> Option<Vec<u8>> {
        None
    }

    fn state_cas(
        &mut self,
        _key: String,
        _expected: Option<Vec<u8>>,
        _replacement: Option<Vec<u8>>,
    ) -> bool {
        false
    }

    fn log(&mut self, _level: LogLevel, _message: String) {}
}

impl HostWithStore<DescriptorCtx> for HasSelf<DescriptorCtx> {
    async fn http(
        _accessor: &wasmtime::component::Accessor<DescriptorCtx, Self>,
        _request: HttpRequest,
    ) -> Result<HttpResponse, TransportError> {
        Err(TransportError::ForbiddenOrigin)
    }

    async fn sleep(
        _accessor: &wasmtime::component::Accessor<DescriptorCtx, Self>,
        _duration_ms: u64,
    ) {
    }
}

impl contract_v1_1::scryer::indexer::host::Host for DescriptorCtx {
    fn monotonic_now_ms(&mut self) -> u64 {
        0
    }

    fn operation_deadline_monotonic_ms(&mut self) -> u64 {
        0
    }

    fn wall_now_ms(&mut self) -> u64 {
        0
    }

    fn config_get(&mut self, _key: String) -> Option<String> {
        None
    }

    fn provider_profile(&mut self) -> Option<Vec<u8>> {
        None
    }

    fn state_get(&mut self, _key: String) -> Option<Vec<u8>> {
        None
    }

    fn state_cas(
        &mut self,
        _key: String,
        _expected: Option<Vec<u8>>,
        _replacement: Option<Vec<u8>>,
    ) -> bool {
        false
    }

    fn log(&mut self, _level: contract_v1_1::scryer::indexer::host::LogLevel, _message: String) {}
}

/// Deliberately inert host services, exactly like the HTTP host above.
///
/// The distinction this implementation has to get right is the one the WIT
/// spells out: **`host-error` is transport failure, capability availability is
/// in-band.** A descriptor extraction runs against a host with no services
/// configured at all, which in Scryer is not an error condition — it is a
/// `PluginHostResponse` carrying `PluginResult::Err(Unsupported)`. Returning
/// `host-error` instead would make a guest that merely *asks* during
/// `describe` look like a broken artifact rather than one running on a bare
/// host, and would train guests to treat a recoverable answer as fatal.
///
/// A well-behaved guest makes no host calls during `describe` at all; this is
/// the floor under that, not a service.
impl family::scryer::host::services::Host for DescriptorCtx {
    async fn host_call(
        &mut self,
        request: Vec<u8>,
    ) -> Result<Vec<u8>, family::scryer::host::services::HostError> {
        inert_host_response(&request)
            .ok_or(family::scryer::host::services::HostError::InvalidRequest)
    }
}

/// The typed family runtime, inert on exactly the same terms as the indexer
/// host above.
///
/// A capability answered here would make descriptor extraction depend on the
/// machine it runs on, so the clocks read zero, every lookup is absent, and
/// the compare-and-swap always fails. `http` is the one that must *refuse*
/// rather than return an empty response: packaging never reaches the network,
/// and `forbidden-origin` says so in the vocabulary the guest already handles.
impl family::scryer::runtime::host::Host for DescriptorCtx {
    async fn monotonic_now_ms(&mut self) -> u64 {
        0
    }

    async fn operation_deadline_monotonic_ms(&mut self) -> u64 {
        0
    }

    async fn wall_now_ms(&mut self) -> u64 {
        0
    }

    async fn config_get(&mut self, _key: String) -> Option<String> {
        None
    }

    async fn provider_profile(&mut self) -> Option<Vec<u8>> {
        None
    }

    async fn state_get(&mut self, _key: String) -> Option<Vec<u8>> {
        None
    }

    async fn state_cas(
        &mut self,
        _key: String,
        _expected: Option<Vec<u8>>,
        _replacement: Option<Vec<u8>>,
    ) -> bool {
        false
    }

    async fn log(&mut self, _level: family::scryer::runtime::host::LogLevel, _message: String) {}
}

impl family::scryer::runtime::host::HostWithStore<DescriptorCtx> for HasSelf<DescriptorCtx> {
    async fn http(
        _accessor: &wasmtime::component::Accessor<DescriptorCtx, Self>,
        _request: family::scryer::runtime::host::HttpRequest,
    ) -> Result<
        family::scryer::runtime::host::HttpResponse,
        family::scryer::runtime::host::TransportError,
    > {
        Err(family::scryer::runtime::host::TransportError::ForbiddenOrigin)
    }

    async fn sleep(
        _accessor: &wasmtime::component::Accessor<DescriptorCtx, Self>,
        _duration_ms: u64,
    ) {
    }
}

/// Payloads belong to a command, and `describe` is none, so every call answers
/// what the contract has for that: `not-available`.
impl held::Host for DescriptorCtx {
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

impl held::HostWithStore<DescriptorCtx> for HasSelf<DescriptorCtx> {
    async fn http(
        _accessor: &wasmtime::component::Accessor<DescriptorCtx, Self>,
        _request: held::HttpRequest,
    ) -> Result<held::HttpResponse, held::HttpError> {
        Err(held::HttpError::Payload(held::PayloadError::NotAvailable))
    }
}

/// Rows belong to a search, so nobody listens to a stream of them here.
impl search_rows::Host for DescriptorCtx {}

impl search_rows::HostWithStore<DescriptorCtx> for HasSelf<DescriptorCtx> {
    fn accept_rows(
        store: Access<'_, DescriptorCtx, Self>,
        _strategy: Option<String>,
        mut rows: StreamReader<search_rows::SearchRow>,
    ) -> wasmtime::Result<()> {
        rows.close(store)
    }
}

impl payload_archive::Host for DescriptorCtx {}

impl payload_archive::HostWithStore<DescriptorCtx> for HasSelf<DescriptorCtx> {
    async fn extract(
        _accessor: &wasmtime::component::Accessor<DescriptorCtx, Self>,
        _request: payload_archive::ExtractRequest,
    ) -> Result<Vec<payload_archive::ExtractedFile>, payload_archive::ExtractError> {
        Err(payload_archive::ExtractError::Payload(
            held::PayloadError::NotAvailable,
        ))
    }
}

/// The same for the file of an add: `describe` has none.
impl add_payload::Host for DescriptorCtx {
    async fn info(&mut self) -> Option<add_payload::PayloadInfo> {
        None
    }

    async fn read(&mut self, _offset: u64, _length: u32) -> Vec<u8> {
        Vec::new()
    }
}

impl add_payload::HostWithStore<DescriptorCtx> for HasSelf<DescriptorCtx> {
    async fn http(
        _accessor: &wasmtime::component::Accessor<DescriptorCtx, Self>,
        _head: add_payload::HttpHead,
        _body: Vec<add_payload::Part>,
    ) -> Result<add_payload::HttpResponse, add_payload::HttpError> {
        Err(add_payload::HttpError::NoPayload)
    }
}

/// Encode the in-band `Unsupported` answer for whatever capability was asked
/// for, without decoding the request's payload.
///
/// This runner deliberately does not depend on the SDK's *capability set*.
/// `PluginHostRequest` and `PluginHostResponse` are parallel enums whose
/// variants are added in lockstep, and postcard frames an enum as a varint
/// discriminant followed by the payload — so echoing the discriminant and
/// appending `PluginResult::Err` (variant 1) plus the error produces the
/// correctly-typed response for a capability this xtask has never heard of.
/// A guest built against a newer SDK therefore still gets `Unsupported`
/// during descriptor extraction rather than a trap, which is the whole point
/// of keeping the capability set out of WIT in the first place.
fn inert_host_response(request: &[u8]) -> Option<Vec<u8>> {
    let (discriminant, _) = read_varint_u32(request)?;
    let error = PluginError {
        code: PluginErrorCode::Unsupported,
        public_message: "Scryer host services are not available during descriptor extraction"
            .to_string(),
        // Both optional fields are filled in on purpose: `PluginError` carries
        // `skip_serializing_if`, which postcard cannot round-trip — a `None`
        // here produces bytes the guest's decoder rejects outright.
        debug_message: Some(
            "the packaging descriptor runner registers every host import inert".to_string(),
        ),
        retry_after_seconds: Some(0),
        details: None,
    };

    let mut encoded = Vec::new();
    write_varint_u32(discriminant, &mut encoded);
    // `PluginResult::Err` is variant 1 for every payload type.
    write_varint_u32(1, &mut encoded);
    encoded.extend_from_slice(&postcard::to_allocvec(&error).ok()?);
    Some(encoded)
}

/// Postcard's unsigned varint: little-endian base-128, high bit continues.
fn read_varint_u32(bytes: &[u8]) -> Option<(u32, usize)> {
    let mut value: u32 = 0;
    for (index, byte) in bytes.iter().take(5).enumerate() {
        value |= u32::from(byte & 0x7f).checked_shl(7 * index as u32)?;
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

fn write_varint_u32(mut value: u32, output: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            output.push(byte);
            return;
        }
        output.push(byte | 0x80);
    }
}

/// Deliberately inert crypto, exactly like the HTTP host above.
///
/// `describe` is a pure function of the artifact and must never decrypt or
/// checksum anything; an archive component that reaches these during descriptor
/// extraction is misbehaving, and gets a rejection rather than a working core.
impl archive_v1_0::scryer::archive::crypto::Host for DescriptorCtx {
    fn aes_cbc_decrypt(
        &mut self,
        _key: Vec<u8>,
        _iv: Vec<u8>,
        _data: Vec<u8>,
    ) -> Result<Vec<u8>, archive_v1_0::scryer::archive::crypto::AesError> {
        Err(archive_v1_0::scryer::archive::crypto::AesError::BadKeyLength)
    }

    fn crc32(&mut self, seed: u32, _data: Vec<u8>) -> u32 {
        seed
    }
}

impl archive_v1_1::scryer::archive::crypto::Host for DescriptorCtx {
    fn aes_cbc_decrypt(
        &mut self,
        _key: Vec<u8>,
        _iv: Vec<u8>,
        _data: Vec<u8>,
    ) -> Result<Vec<u8>, archive_v1_1::scryer::archive::crypto::AesError> {
        Err(archive_v1_1::scryer::archive::crypto::AesError::BadKeyLength)
    }

    fn crc32(&mut self, seed: u32, _data: Vec<u8>) -> u32 {
        seed
    }

    fn crc(
        &mut self,
        _algorithm: archive_v1_1::scryer::archive::crypto::CrcAlgorithm,
        seed: Option<u64>,
        _data: Vec<u8>,
    ) -> Result<u64, archive_v1_1::scryer::archive::crypto::CrcError> {
        Ok(seed.unwrap_or_default())
    }
}

impl contract_v1_1::scryer::indexer::host::HostWithStore<DescriptorCtx> for HasSelf<DescriptorCtx> {
    async fn http(
        _accessor: &wasmtime::component::Accessor<DescriptorCtx, Self>,
        _request: contract_v1_1::scryer::indexer::host::HttpRequest,
    ) -> Result<
        contract_v1_1::scryer::indexer::host::HttpResponse,
        contract_v1_1::scryer::indexer::host::TransportError,
    > {
        Err(contract_v1_1::scryer::indexer::host::TransportError::ForbiddenOrigin)
    }

    async fn sleep(
        _accessor: &wasmtime::component::Accessor<DescriptorCtx, Self>,
        _duration_ms: u64,
    ) {
    }

    async fn emit_strategy_event(
        _accessor: &wasmtime::component::Accessor<DescriptorCtx, Self>,
        _event: Vec<u8>,
    ) -> Result<(), contract_v1_1::scryer::indexer::host::StrategyEventError> {
        Err(contract_v1_1::scryer::indexer::host::StrategyEventError::NoActivePlan)
    }
}

/// A plugin's descriptor, read from its `describe` export.
pub(crate) struct DescribedPlugin {
    /// The descriptor as far as the SDK this tool is built against reads it.
    /// A plugin built against a newer SDK can declare fields this view lacks.
    pub(crate) descriptor: PluginDescriptor,
    /// The document exactly as the plugin wrote it. This, not `descriptor`, is
    /// what a packaged artifact carries: writing the typed view back out would
    /// drop every field this tool's SDK does not know.
    pub(crate) document: Vec<u8>,
}

/// The bytes are not a component. Every plugin artifact is one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NotAComponent;

impl fmt::Display for NotAComponent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("not a WebAssembly component")
    }
}

impl std::error::Error for NotAComponent {}

/// Refuse anything that is not a component, a core module included.
pub(crate) fn require_component(wasm: &[u8]) -> Result<(), NotAComponent> {
    if wasm.starts_with(b"\0asm\r\0\x01\0") {
        Ok(())
    } else {
        Err(NotAComponent)
    }
}

/// Call `describe` on a component built for `runtime`.
pub(crate) fn describe_component(wasm: &[u8], runtime: WasiTarget) -> Result<DescribedPlugin> {
    require_component(wasm)?;

    let mut config = Config::new();
    config.wasm_component_model(true);
    // Since `scryer:subtitle@1.1.0` a family component's `process` is lifted
    // as an `async func`. The engine rejects such an artifact outright without
    // this, which would read as "not a plugin" during packaging rather than as
    // a missing engine feature.
    config.wasm_component_model_async(true);
    let engine = Engine::new(&config)
        .map_err(|error| anyhow!("create component descriptor engine: {error:#}"))?;
    let component = Component::from_binary(&engine, wasm)
        .map_err(|error| anyhow!("compile plugin component: {error:#}"))?;
    let mut linker = Linker::new(&engine);
    wasi_generation::add_to_linker(&mut linker, runtime)?;
    contract_v1_0::IndexerPlugin::add_to_linker::<DescriptorCtx, HasSelf<DescriptorCtx>>(
        &mut linker,
        |ctx| ctx,
    )
    .map_err(|error| anyhow!("register indexer 1.0 component descriptor host: {error:#}"))?;
    contract_v1_1::IndexerPlugin::add_to_linker::<DescriptorCtx, HasSelf<DescriptorCtx>>(
        &mut linker,
        |ctx| ctx,
    )
    .map_err(|error| anyhow!("register indexer 1.1 component descriptor host: {error:#}"))?;
    search_rows::add_to_linker::<DescriptorCtx, HasSelf<DescriptorCtx>>(&mut linker, |ctx| ctx)
        .map_err(|error| anyhow!("register search rows for descriptors: {error:#}"))?;
    // Archive extractors import `crypto` instead of the indexer host. Every
    // world here is registered on the same linker and an unused import costs
    // nothing, so one instantiate path serves all of them — what distinguishes
    // the families is the `describe` document they return, not how they are run.
    archive_v1_0::ArchiveExtractor::add_to_linker::<DescriptorCtx, HasSelf<DescriptorCtx>>(
        &mut linker,
        |ctx| ctx,
    )
    .map_err(|error| anyhow!("register archive component descriptor host: {error:#}"))?;
    archive_v1_1::ArchiveExtractor::add_to_linker::<DescriptorCtx, HasSelf<DescriptorCtx>>(
        &mut linker,
        |ctx| ctx,
    )
    .map_err(|error| anyhow!("register archive 1.1 component descriptor host: {error:#}"))?;
    // Bound per *interface*, not per world: subtitles, download clients and
    // notifications import the identical `scryer:host/services@1.0.0`, so
    // registering each family world in turn would be a duplicate definition
    // rather than three registrations.
    family::scryer::host::services::add_to_linker::<DescriptorCtx, HasSelf<DescriptorCtx>>(
        &mut linker,
        |ctx| ctx,
    )
    .map_err(|error| anyhow!("register shared host services for descriptors: {error:#}"))?;
    // The typed family runtime, for the same reason: one interface, shared by
    // every family world that adopts it. A family component built against the
    // 1.0.0 worlds simply does not import it, and an unused registration costs
    // nothing.
    family::scryer::runtime::host::add_to_linker::<DescriptorCtx, HasSelf<DescriptorCtx>>(
        &mut linker,
        |ctx| ctx,
    )
    .map_err(|error| anyhow!("register the typed family runtime for descriptors: {error:#}"))?;
    // The payload interfaces of the worlds that leave files on the host.
    held::add_to_linker::<DescriptorCtx, HasSelf<DescriptorCtx>>(&mut linker, |ctx| ctx)
        .map_err(|error| anyhow!("register held payloads for descriptors: {error:#}"))?;
    payload_archive::add_to_linker::<DescriptorCtx, HasSelf<DescriptorCtx>>(&mut linker, |ctx| ctx)
        .map_err(|error| anyhow!("register payload archives for descriptors: {error:#}"))?;
    add_payload::add_to_linker::<DescriptorCtx, HasSelf<DescriptorCtx>>(&mut linker, |ctx| ctx)
        .map_err(|error| anyhow!("register the payload of an add for descriptors: {error:#}"))?;
    let mut store = Store::new(
        &engine,
        DescriptorCtx {
            table: ResourceTable::new(),
            wasi: WasiCtxBuilder::new().build(),
        },
    );
    let instance = block_on(linker.instantiate_async(&mut store, &component))
        .map_err(|error| anyhow!("instantiate plugin component descriptor: {error:#}"))?;
    let describe = instance
        .get_typed_func::<(), (Vec<u8>,)>(&mut store, "describe")
        .map_err(|error| {
            anyhow!("plugin component lacks a compatible describe export: {error:#}")
        })?;
    let (encoded,) = block_on(
        store.run_concurrent(async move |accessor| describe.call_concurrent(accessor, ()).await),
    )
    .map_err(|error| anyhow!("plugin component descriptor scheduling failed: {error:#}"))?
    .map_err(|error| anyhow!("plugin component describe failed: {error:#}"))?;
    let descriptor = serde_json::from_slice(&encoded).map_err(|error| {
        anyhow!("plugin component describe returned invalid UTF-8 JSON: {error}")
    })?;
    if encoded.is_empty() {
        bail!("plugin component describe returned an empty descriptor")
    }
    Ok(DescribedPlugin {
        descriptor,
        document: encoded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use scryer_plugin_sdk::PluginKind;
    use scryer_plugin_sdk::PluginResult;
    use scryer_plugin_sdk::host::{PluginConfigGetRequest, PluginHostRequest, PluginHostResponse};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    use crate::wasi_generation::WasiGenerationError;

    const HELD: &str = "scryer:payload/held@1.0.0";
    /// The runtime the example components are built for, unless a test names one.
    const RUNTIME: WasiTarget = WasiTarget::Wasip2;

    /// One component per contract that holds payloads on the host, built once
    /// per runtime, the way a plugin is. Needs the runtime's target.
    fn held_worlds(runtime: WasiTarget) -> &'static Path {
        static WASIP2: OnceLock<PathBuf> = OnceLock::new();
        static WASIP3: OnceLock<PathBuf> = OnceLock::new();
        let built = match runtime {
            WasiTarget::Wasip1 => panic!("{runtime} has no components"),
            WasiTarget::Wasip2 => &WASIP2,
            WasiTarget::Wasip3 => &WASIP3,
        };
        built.get_or_init(|| {
            let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../pdk/scryer-plugin-conformance/tests/fixtures/held_worlds");
            let target = fixture.join("target");
            let status = Command::new(env!("CARGO"))
                .args(["build", "--locked", "--release", "--examples"])
                .args(["--target", runtime.as_str(), "--manifest-path"])
                .arg(fixture.join("Cargo.toml"))
                .arg("--target-dir")
                .arg(&target)
                .status()
                .expect("cargo runs");
            assert!(status.success(), "the example components do not build");
            target.join(runtime.as_str()).join("release/examples")
        })
    }

    /// Describes `example`, having checked that it does import `payloads`.
    fn describe_held_world(example: &str, payloads: &[&str]) -> PluginDescriptor {
        describe_with_imports(
            &held_worlds(RUNTIME).join(format!("{example}.wasm")),
            payloads,
        )
    }

    fn describe_with_imports(component: &Path, expected: &[&str]) -> PluginDescriptor {
        let wasm = std::fs::read(component).unwrap();
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        let engine = Engine::new(&config).unwrap();
        let component = Component::from_binary(&engine, &wasm).unwrap();
        let imports: Vec<String> = component
            .component_type()
            .imports(&engine)
            .map(|(name, _)| name.to_string())
            .collect();
        for interface in expected {
            assert!(imports.iter().any(|name| name == interface), "{imports:?}");
        }
        describe_component(&wasm, RUNTIME)
            .expect("the component is described")
            .descriptor
    }

    /// A component with nothing in it.
    const EMPTY_COMPONENT: &[u8] = b"\0asm\r\0\x01\0";

    #[test]
    fn a_core_module_is_not_described() {
        let error = describe_component(b"\0asm\x01\0\0\0", RUNTIME)
            .err()
            .expect("a core module is refused");
        assert_eq!(error.downcast_ref::<NotAComponent>(), Some(&NotAComponent));
    }

    #[test]
    fn a_runtime_without_components_is_refused_by_cause() {
        let error = describe_component(EMPTY_COMPONENT, WasiTarget::Wasip1)
            .err()
            .expect("the runtime is refused");
        assert_eq!(
            error.downcast_ref::<WasiGenerationError>(),
            Some(&WasiGenerationError::NoComponents {
                target: WasiTarget::Wasip1,
            }),
            "{error:#}"
        );
    }

    /// The same source built for both generations: the Preview 3 component
    /// imports Preview 3, only the Preview 3 linker runs it, and it writes the
    /// same descriptor.
    #[test]
    fn a_wasip3_component_is_described() {
        let read = |runtime| {
            std::fs::read(held_worlds(runtime).join("subtitle_v1_2.wasm")).expect("a component")
        };
        let wasip3 = read(WasiTarget::Wasip3);

        assert!(
            describe_component(&wasip3, WasiTarget::Wasip2).is_err(),
            "the component does not need Preview 3"
        );
        let described = describe_component(&wasip3, WasiTarget::Wasip3)
            .expect("the Preview 3 component is described");
        assert_eq!(described.descriptor.id, "held-subtitle");
        assert_eq!(
            described.document,
            describe_component(&read(WasiTarget::Wasip2), WasiTarget::Wasip2)
                .expect("the Preview 2 component is described")
                .document
        );
    }

    #[test]
    fn an_indexer_1_2_is_described() {
        let descriptor = describe_held_world("indexer_v1_2", &[HELD]);
        assert_eq!(descriptor.id, "held-indexer");
        assert_eq!(descriptor.kind(), PluginKind::Indexer);
    }

    #[test]
    fn an_indexer_1_3_is_described() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pdk/scryer-plugin-conformance/tests/fixtures/search_rows");
        let target = fixture.join("target");
        let status = Command::new(env!("CARGO"))
            .args(["build", "--locked", "--release"])
            .args(["--target", RUNTIME.as_str(), "--manifest-path"])
            .arg(fixture.join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&target)
            .status()
            .expect("cargo runs");
        assert!(status.success(), "the example indexer does not build");
        let descriptor = describe_with_imports(
            &target
                .join(RUNTIME.as_str())
                .join("release/search_rows_fixture.wasm"),
            &[HELD, "scryer:indexer/results@1.3.0"],
        );
        assert_eq!(descriptor.id, "search-rows");
        assert_eq!(descriptor.kind(), PluginKind::Indexer);
    }

    #[test]
    fn a_subtitle_1_2_is_described() {
        let descriptor =
            describe_held_world("subtitle_v1_2", &[HELD, "scryer:payload/archive@1.0.0"]);
        assert_eq!(descriptor.id, "held-subtitle");
        assert_eq!(descriptor.kind(), PluginKind::SubtitleProvider);
    }

    #[test]
    fn a_list_1_1_is_described() {
        let descriptor = describe_held_world("list_v1_1", &[HELD]);
        assert_eq!(descriptor.id, "held-list");
        assert_eq!(descriptor.kind(), PluginKind::ListProvider);
    }

    #[test]
    fn a_notification_1_1_is_described() {
        let descriptor = describe_held_world("notification_v1_1", &[HELD]);
        assert_eq!(descriptor.id, "held-notification");
        assert_eq!(descriptor.kind(), PluginKind::Notification);
    }

    #[test]
    fn an_archive_1_2_is_described() {
        let descriptor = describe_held_world("archive_v1_2", &[HELD]);
        assert_eq!(descriptor.id, "held-archive");
        assert_eq!(descriptor.kind(), PluginKind::ArchiveExtractor);
    }

    #[test]
    fn an_archive_1_3_is_described() {
        let descriptor = describe_held_world("archive_v1_3", &[HELD]);
        assert_eq!(descriptor.id, "async-archive");
        assert_eq!(descriptor.kind(), PluginKind::ArchiveExtractor);
    }

    #[test]
    fn a_download_client_1_1_is_described() {
        let descriptor = describe_held_world(
            "download_client_v1_1",
            &["scryer:download-client/payload@1.1.0"],
        );
        assert_eq!(descriptor.id, "held-download-client");
        assert_eq!(descriptor.kind(), PluginKind::DownloadClient);
    }

    #[test]
    fn descriptor_config_fields_support_form_controls() {
        let value = serde_json::json!({
            "key": "profile_id",
            "label": "Provider",
            "field_type": "filtered_select",
            "required": false,
            "options": [{ "value": "custom", "label": "Custom" }],
            "advanced": true,
            "visible_when": { "key": "mode", "op": "eq", "values": ["custom"] },
            "required_when": { "key": "mode", "op": "not_in", "values": [""] }
        });
        let encoded = serde_json::to_vec(&value).expect("encode descriptor field");
        let field: scryer_plugin_sdk::ConfigFieldDef =
            serde_json::from_slice(&encoded).expect("decode current plugin form controls");
        let decoded = serde_json::to_value(field).expect("serialize descriptor field");
        for key in [
            "field_type",
            "advanced",
            "visible_when",
            "required_when",
            "options",
        ] {
            assert_eq!(decoded[key], value[key], "descriptor field {key} was lost");
        }
    }

    #[test]
    fn a_describe_time_host_call_answers_unsupported_in_band() {
        let request =
            postcard::to_allocvec(&PluginHostRequest::ConfigGet(PluginConfigGetRequest {
                key: "base_url".to_string(),
            }))
            .expect("encode request");

        let encoded = inert_host_response(&request).expect("the runner always answers");
        let response: PluginHostResponse =
            postcard::from_bytes(&encoded).expect("the answer is a well-formed host response");

        match response {
            PluginHostResponse::ConfigGet(PluginResult::Err(error)) => {
                assert_eq!(error.code, PluginErrorCode::Unsupported);
            }
            other => panic!("descriptor extraction answered the wrong operation: {other:?}"),
        }
    }

    /// The forward-compatibility property: a capability this xtask's SDK does
    /// not know still gets the correctly-typed in-band answer, because the
    /// discriminant is echoed rather than interpreted.
    #[test]
    fn an_unknown_capability_still_gets_its_own_response_variant() {
        // Discriminant 12 is `ArchiveExtract` in the SDK that ships with the
        // component family hosts, and does not exist in the published one.
        let mut request = vec![12u8];
        request.extend_from_slice(&[0, 2, b'x', b'z', 0, 0]);

        let encoded = inert_host_response(&request).expect("the runner always answers");
        assert_eq!(
            encoded[0], 12,
            "the response must match the request variant"
        );
        assert_eq!(encoded[1], 1, "PluginResult::Err is variant 1");
    }

    #[test]
    fn varints_round_trip_across_the_continuation_boundary() {
        for value in [0u32, 1, 12, 127, 128, 300, u32::MAX] {
            let mut encoded = Vec::new();
            write_varint_u32(value, &mut encoded);
            assert_eq!(read_varint_u32(&encoded), Some((value, encoded.len())));
        }
    }
}
