//! Conformance against the real Scryer download-client host, run on the
//! RELEASE artifact.
//!
//! The world is linked as `scryer:download-client/download-client@1.0.0`, the
//! shared `scryer:host/services@1.0.0` import is served by the scripted
//! stand-in for `CommandHost` in the crate root, WASI Preview 2 comes from the
//! linker, and `process` carries the `PluginCommandRequest` JSON envelope.
//!
//! The migration to the component ABI was transport-only, so the operation
//! bodies stay pinned by each plugin's own unit tests, which run unchanged.
//! What this suite adds is the half a unit test cannot reach: that the artifact
//! instantiates under the real world with the right import set, that `describe`
//! is pure, that `process` reaches host services through the one import, and
//! that a refused service stays in-band instead of becoming a world-level
//! `invocation-error`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use scryer_plugin_sdk::command::{
    PluginCommand, PluginCommandRequest, PluginCommandResponse, PluginCommandResult,
    PluginDownloadClientCommand, PluginDownloadClientCommandResult, PluginSubtitleCommand,
};
use scryer_plugin_sdk::host::{PluginHostRequest, PluginHostResponse, PluginHttpRequest};
use scryer_plugin_sdk::{PluginResult, SubtitlePluginValidateConfigRequest};
use wasmtime::component::{Accessor, Component, HasSelf, Linker};
use wasmtime::{Engine, Store};
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

use crate::component::{FamilyComponent, engine, imports, load};
use crate::{
    ConfigSource, Ctx, DefaultResponder, DescriptorExpectation, HostErrorKind, HostResponder,
    HttpReply, HttpRoute, HttpScript, Script, StateSource, assert_describe_was_pure,
    build_plugin_wasm, default_respond, descriptor_from,
};

mod download_client_world {
    wasmtime::component::bindgen!({
        world: "scryer:download-client/download-client@1.0.0",
        // Host and guest bindings consume the same versioned PDK contracts.
        path: ["../scryer-plugin-pdk/wit/host-v1.0.0", "../scryer-plugin-pdk/wit/download-client-v1.0.0"],
    });
}

/// The contract that keeps the file of an add on the host.
mod held_download_client_world {
    wasmtime::component::bindgen!({
        world: "scryer:download-client/download-client@1.1.0",
        path: ["../scryer-plugin-pdk/wit/host-v1.0.0", "../scryer-plugin-pdk/wit/runtime-v1.0.0", "../scryer-plugin-pdk/wit/download-client-v1.1.0"],
        with: {
            "scryer:host/services@1.0.0": super::download_client_world::scryer::host::services,
        },
        imports: { default: async },
        exports: { default: async },
    });
}

/// A download-client component of either contract.
pub type DownloadClient = FamilyComponent;

const PAYLOAD: &str = "scryer:download-client/payload@1.1.0";

use download_client_world::scryer::host::services::{Host as ServicesHost, HostError};
use held_download_client_world::scryer::download_client::payload;
use held_download_client_world::scryer::runtime::host as runtime;

impl<R: HostResponder> ServicesHost for Ctx<R> {
    /// The shared host import, standing in for Scryer's `CommandHost`.
    ///
    /// `host-error` is reserved for the transport: a request that cannot be
    /// decoded. Everything a real host would refuse — an unconfigured
    /// capability, a denied origin — is a well-formed response carrying a typed
    /// `PluginError`, and answering that way here is what makes the in-band
    /// assertion meaningful.
    fn host_call(&mut self, request: Vec<u8>) -> Result<Vec<u8>, HostError> {
        self.host_call_bytes(request).map_err(|error| match error {
            HostErrorKind::InvalidRequest => HostError::InvalidRequest,
            HostErrorKind::Failed => HostError::Failed,
        })
    }
}

/// The typed runtime of the 1.1 world, which the PDK gives a client no way to
/// call: a client asks through [`ServicesHost::host_call`] in both contracts.
impl<R: HostResponder> runtime::Host for Ctx<R> {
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

    async fn log(&mut self, level: runtime::LogLevel, message: String) {
        eprintln!("[guest {level:?}] {message}");
    }
}

impl<R: HostResponder> runtime::HostWithStore<Ctx<R>> for HasSelf<Ctx<R>> {
    async fn http(
        _accessor: &Accessor<Ctx<R>, Self>,
        _request: runtime::HttpRequest,
    ) -> Result<runtime::HttpResponse, runtime::TransportError> {
        Err(runtime::TransportError::ForbiddenOrigin)
    }

    async fn sleep(_accessor: &Accessor<Ctx<R>, Self>, _duration_ms: u64) {}
}

/// The most one `read` answers with.
const MAX_PAYLOAD_READ: usize = 1024 * 1024;

/// The file is the script's, and a request built around it goes to the same
/// responder as every other, with the body the client would have sent itself.
impl<R: HostResponder> payload::Host for Ctx<R> {
    async fn info(&mut self) -> Option<payload::PayloadInfo> {
        let file = self.script.payload.as_ref()?;
        Some(payload::PayloadInfo {
            length: file.len() as u64,
        })
    }

    async fn read(&mut self, offset: u64, length: u32) -> Vec<u8> {
        let rest = self
            .script
            .payload
            .as_deref()
            .zip(usize::try_from(offset).ok())
            .and_then(|(file, offset)| file.get(offset..))
            .unwrap_or_default();
        let wanted = rest.len().min(length as usize).min(MAX_PAYLOAD_READ);
        // Less than was asked for, which the contract allows and is not the end.
        rest[..wanted.div_ceil(2)].to_vec()
    }
}

impl<R: HostResponder> Ctx<R> {
    fn send_payload(
        &mut self,
        head: payload::HttpHead,
        parts: Vec<payload::Part>,
    ) -> Result<payload::HttpResponse, payload::HttpError> {
        let named = parts
            .iter()
            .filter(|part| !matches!(part, payload::Part::Bytes(_)))
            .count();
        if named > 1 {
            return Err(payload::HttpError::RepeatedPayload);
        }
        if named == 1 && self.script.payload.is_none() {
            return Err(payload::HttpError::NoPayload);
        }
        let file = self.script.payload.as_deref().unwrap_or_default();
        let mut body = Vec::new();
        for part in &parts {
            match part {
                payload::Part::Bytes(bytes) => body.extend_from_slice(bytes),
                payload::Part::Payload => body.extend_from_slice(file),
                payload::Part::PayloadBase64 => {
                    body.extend_from_slice(STANDARD.encode(file).as_bytes());
                }
            }
        }
        self.script.calls.push("payload_http".to_string());
        let request = PluginHttpRequest {
            url: head.url,
            method: Some(head.method),
            headers: head
                .headers
                .into_iter()
                .map(|header| (header.name, header.value))
                .collect(),
            body,
        };
        match self.dispatch(PluginHostRequest::Http(request)) {
            Ok(PluginHostResponse::Http(PluginResult::Ok(response))) => Ok(payload::HttpResponse {
                status: response.status,
                headers: response
                    .headers
                    .into_iter()
                    .map(|(name, value)| runtime::Header { name, value })
                    .collect(),
                body: response.body,
            }),
            Ok(PluginHostResponse::Http(PluginResult::Err(_))) => Err(
                payload::HttpError::Transport(runtime::TransportError::ForbiddenOrigin),
            ),
            Ok(_) | Err(_) => Err(payload::HttpError::Transport(
                runtime::TransportError::Transport,
            )),
        }
    }
}

impl<R: HostResponder> payload::HostWithStore<Ctx<R>> for HasSelf<Ctx<R>> {
    async fn http(
        accessor: &Accessor<Ctx<R>, Self>,
        head: payload::HttpHead,
        body: Vec<payload::Part>,
    ) -> Result<payload::HttpResponse, payload::HttpError> {
        accessor.with(|mut access| access.get().send_payload(head, body))
    }
}

// ---------------------------------------------------------------------------
// Driving the component
// ---------------------------------------------------------------------------

/// A store and an instantiated component, with the shared switchboard behind
/// the world's one import.
pub fn instantiate(wasm_path: &Path, script: Script) -> (Store<Ctx>, DownloadClient) {
    instantiate_with(wasm_path, script, DefaultResponder)
}

/// The same, for a client that answers host-call variants of its own.
pub fn instantiate_with<R: HostResponder>(
    wasm_path: &Path,
    script: Script,
    responder: R,
) -> (Store<Ctx<R>>, DownloadClient) {
    instantiate_ctx(wasm_path, Ctx::new(script, responder))
}

fn instantiate_ctx<R: HostResponder>(
    wasm_path: &Path,
    ctx: Ctx<R>,
) -> (Store<Ctx<R>>, DownloadClient) {
    let engine = engine();
    let component = load(&engine, wasm_path);
    let linker = linker::<R>(&engine);

    let mut store = Store::new(&engine, ctx);
    store.limiter(|ctx| &mut ctx.memory);
    let plugin = DownloadClient::instantiate(&mut store, &component, &linker)
        .expect("instantiate the download-client component");
    (store, plugin)
}

fn linker<R: HostResponder>(engine: &Engine) -> Linker<Ctx<R>> {
    let mut linker = Linker::new(engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker).expect("register WASI Preview 2");
    download_client_world::DownloadClient::add_to_linker::<Ctx<R>, HasSelf<Ctx<R>>>(
        &mut linker,
        |ctx| ctx,
    )
    .expect("register the shared host services");
    runtime::add_to_linker::<Ctx<R>, HasSelf<Ctx<R>>>(&mut linker, |ctx| ctx)
        .expect("register the typed runtime");
    payload::add_to_linker::<Ctx<R>, HasSelf<Ctx<R>>>(&mut linker, |ctx| ctx)
        .expect("register the payload of an add");
    linker
}

/// The component satisfies the contract its imports say it was built against.
fn assert_world(engine: &Engine, component: &Component) {
    let pre = linker::<DefaultResponder>(engine)
        .instantiate_pre(component)
        .expect("every import of the artifact is one the host has");
    if imports(component, PAYLOAD) {
        held_download_client_world::DownloadClientPre::new(pre)
            .map(drop)
            .expect("the artifact must satisfy scryer:download-client/download-client@1.1.0");
    } else {
        download_client_world::DownloadClientPre::new(pre)
            .map(drop)
            .expect("the artifact must satisfy scryer:download-client/download-client@1.0.0");
    }
}

/// Send one download-client command through `process` and decode the family
/// result out of the envelope.
pub fn call_download_client<R: HostResponder>(
    store: &mut Store<Ctx<R>>,
    plugin: &DownloadClient,
    command: PluginDownloadClientCommand,
) -> PluginDownloadClientCommandResult {
    let request = serde_json::to_vec(&PluginCommandRequest::new(PluginCommand::DownloadClient(
        command,
    )))
    .expect("encode the command envelope");
    let encoded = plugin
        .call_process(store, &request)
        .expect("process call itself succeeds")
        .expect("process returned an invocation-error");
    let response: PluginCommandResponse =
        serde_json::from_slice(&encoded).unwrap_or_else(|error| {
            panic!(
                "process did not return a command response ({error}): {}",
                String::from_utf8_lossy(&encoded)
            )
        });
    match response.response {
        PluginCommandResult::DownloadClient(result) => result,
        other => panic!("process answered another family: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Measuring an add
// ---------------------------------------------------------------------------

/// Which file an add hands the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddPayload {
    Torrent,
    Nzb,
}

/// One client's add, for a measurement that reports and never gates.
pub struct AddMeasurement {
    pub config: BTreeMap<String, String>,
    pub payload: AddPayload,
    /// A folder the component sees as `/folder`, for a client that writes files.
    pub folder: Option<PathBuf>,
}

impl AddMeasurement {
    pub fn new(payload: AddPayload, config: &[(&str, &str)]) -> Self {
        Self {
            config: config
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            payload,
            folder: None,
        }
    }

    pub fn folder(mut self, folder: &Path) -> Self {
        self.folder = Some(folder.to_path_buf());
        self
    }
}

/// Answers every HTTP request from a closure and forwards the rest.
struct Answering<F>(F);

impl<F> HostResponder for Answering<F>
where
    F: FnMut(&PluginHttpRequest) -> HttpReply + Send + 'static,
{
    fn respond(
        &mut self,
        request: PluginHostRequest,
        script: &mut Script,
    ) -> Result<PluginHostResponse, HostErrorKind> {
        if let PluginHostRequest::Http(http) = &request {
            script.http = HttpScript::Routed(vec![HttpRoute::any((self.0)(http))]);
        }
        default_respond(request, script)
    }
}

/// A synthetic file of about `size` bytes: a torrent whose piece hashes make
/// up the length, or an NZB padded with segments.
pub fn synthetic_payload(payload: AddPayload, size: usize) -> Vec<u8> {
    match payload {
        AddPayload::Torrent => {
            let pieces = size / 20 * 20;
            let mut torrent = format!(
                "d8:announce34:http://tracker.example.invalid/ann4:infod6:lengthi{}e4:name23:Synthetic.Series.S01E0112:piece lengthi16384e6:pieces{pieces}:",
                pieces as u64 / 20 * 16384,
            )
            .into_bytes();
            torrent.extend((0..pieces).map(|index| (index % 251) as u8));
            torrent.extend_from_slice(b"ee");
            torrent
        }
        AddPayload::Nzb => {
            let mut nzb = String::from(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\"><file poster=\"synthetic\" date=\"1700000000\" subject=\"Synthetic.Series.S01E01\"><groups><group>alt.binaries.synthetic</group></groups><segments>",
            );
            let mut number = 0_u64;
            while nzb.len() < size {
                number += 1;
                nzb.push_str(&format!(
                    "<segment bytes=\"716800\" number=\"{number}\">part{number:09}@example.invalid</segment>"
                ));
            }
            nzb.push_str("</segments></file></nzb>");
            nzb.into_bytes()
        }
    }
}

fn contains(body: &[u8], part: &[u8]) -> bool {
    // The needle is as long as the file, so only a few places can start it.
    body.len() >= part.len() && (0..=body.len() - part.len()).any(|at| body[at..].starts_with(part))
}

// ---------------------------------------------------------------------------
// The family's default check set
// ---------------------------------------------------------------------------

/// One of the shared checks, for a client that opts out and asserts something
/// stronger locally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    ArtifactIsAComponent,
    WorldConformance,
    Describe,
    ProcessReachesHostServices,
    RefusedHostStaysInBand,
    AnotherFamilyIsAnInvocationError,
}

/// The download-client conformance suite, configured per plugin.
pub struct DownloadClientConformance {
    manifest_dir: String,
    plugin_id: String,
    provider_type: String,
    wasm_name: String,
    descriptor: Vec<DescriptorExpectation>,
    skipped: Vec<Check>,
}

impl DownloadClientConformance {
    /// `manifest_dir` must be `env!("CARGO_MANIFEST_DIR")` expanded in the
    /// plugin's own test binary: inside this library the macro would resolve to
    /// this library's directory instead.
    pub fn new(manifest_dir: &str, plugin_id: &str) -> Self {
        Self {
            manifest_dir: manifest_dir.to_string(),
            plugin_id: plugin_id.to_string(),
            provider_type: plugin_id.to_string(),
            wasm_name: format!("{}_download_client.wasm", plugin_id.replace('-', "_")),
            descriptor: Vec::new(),
            skipped: Vec::new(),
        }
    }

    /// The release artifact's file name.
    pub fn wasm(mut self, wasm_name: &str) -> Self {
        self.wasm_name = wasm_name.to_string();
        self
    }

    /// The descriptor's `provider_type`, when it differs from the plugin id.
    pub fn provider_type(mut self, provider_type: &str) -> Self {
        self.provider_type = provider_type.to_string();
        self
    }

    /// An extra descriptor field this client pins.
    pub fn expects_descriptor(mut self, path: &[&str], value: serde_json::Value) -> Self {
        self.descriptor
            .push(DescriptorExpectation::new(path, value));
        self
    }

    /// Drop one shared check, because the plugin asserts something stronger in
    /// its own file.
    pub fn without(mut self, check: Check) -> Self {
        self.skipped.push(check);
        self
    }

    /// The built release artifact.
    pub fn wasm_path(&self) -> PathBuf {
        build_plugin_wasm(&self.manifest_dir, &self.wasm_name)
    }

    /// A Scryer configured with nothing at all — the family's baseline script.
    pub fn refusing_script(&self) -> Script {
        Script::default()
    }

    /// Add one synthetic file per size and print the linear memory each took.
    /// `answers` builds the client's stand-in for one add.
    pub fn measure_add<F>(&self, measurement: &AddMeasurement, answers: impl Fn() -> F)
    where
        F: FnMut(&PluginHttpRequest) -> HttpReply + Send + 'static,
    {
        for size in [10_000_000, 40_000_000] {
            let file = synthetic_payload(measurement.payload, size);
            let store = self.add_file(measurement, answers(), file);
            println!(
                "{} add of {size} bytes: {} bytes of linear memory",
                self.plugin_id,
                store.data().memory.bytes
            );
        }
    }

    /// The component leaves the file of an add on the host, and the client
    /// still gets the whole of it once: in a request, or in the folder.
    pub fn assert_an_add_leaves_the_file_on_the_host<F>(
        &self,
        measurement: &AddMeasurement,
        answers: F,
    ) where
        F: FnMut(&PluginHttpRequest) -> HttpReply + Send + 'static,
    {
        assert!(
            imports(&load(&engine(), &self.wasm_path()), PAYLOAD),
            "the artifact does not import {PAYLOAD}"
        );
        // Longer than one chunk of a payload, and no multiple of one.
        let file = synthetic_payload(measurement.payload, 700_001);
        let store = self.add_file(measurement, answers, file.clone());
        if let Some(folder) = &measurement.folder {
            let written = std::fs::read_dir(folder)
                .expect("list the folder")
                .map(|entry| std::fs::read(entry.expect("an entry").path()).expect("a file"))
                .collect::<Vec<_>>();
            assert!(
                written == [file],
                "the folder does not hold exactly the file"
            );
            return;
        }
        let encoded = STANDARD.encode(&file);
        let script = &store.data().script;
        let carrying = script
            .requests
            .iter()
            .filter(|request| {
                contains(&request.body, &file) || contains(&request.body, encoded.as_bytes())
            })
            .count();
        assert_eq!(carrying, 1, "{:?}", script.calls);
        assert!(script.made_call("payload_http"), "{:?}", script.calls);
    }

    /// One add of `file`, which the host holds when the contract of the
    /// artifact says so and the request carries otherwise.
    fn add_file<F>(
        &self,
        measurement: &AddMeasurement,
        answers: F,
        file: Vec<u8>,
    ) -> Store<Ctx<Answering<F>>>
    where
        F: FnMut(&PluginHttpRequest) -> HttpReply + Send + 'static,
    {
        let wasm_path = self.wasm_path();
        let held = imports(&load(&engine(), &wasm_path), PAYLOAD);
        let (mut source, field) = match measurement.payload {
            AddPayload::Torrent => (
                serde_json::json!({
                    "kind": "torrent_bytes",
                    "torrent_file_name": "Synthetic.Series.S01E01.torrent",
                }),
                "torrent_bytes_base64",
            ),
            AddPayload::Nzb => (
                serde_json::json!({
                    "kind": "nzb",
                    "nzb_file_name": "Synthetic.Series.S01E01.nzb",
                }),
                "nzb_bytes_base64",
            ),
        };
        if !held {
            source[field] = STANDARD.encode(&file).into();
        }
        let add = serde_json::from_value(serde_json::json!({
            "source": source,
            "release": {
                "release_title": "Synthetic.Series.S01E01",
                "info_hash_v1": "0123456789abcdef0123456789abcdef01234567",
            },
            "title": {"title_name": "Synthetic Series", "media_facet": "series", "tags": []},
            "routing": {},
        }))
        .expect("an add request");

        let script = Script {
            config: ConfigSource::Resolved(measurement.config.clone()),
            state: StateSource::Stored(BTreeMap::new()),
            payload: held.then_some(file),
            ..Default::default()
        };
        let mut wasi = WasiCtxBuilder::new();
        wasi.inherit_stderr();
        if let Some(folder) = &measurement.folder {
            std::fs::create_dir_all(folder).expect("create the measurement folder");
            wasi.preopened_dir(folder, "/folder", FsPerms::ReadWrite)
                .expect("open the measurement folder");
        }
        let (mut store, plugin) = instantiate_ctx(
            &wasm_path,
            Ctx::with_wasi(script, Answering(answers), wasi.build()),
        );
        let result =
            call_download_client(&mut store, &plugin, PluginDownloadClientCommand::Add(add));
        assert!(
            matches!(
                result,
                PluginDownloadClientCommandResult::Add(PluginResult::Ok(_))
            ),
            "{result:?}"
        );
        store
    }

    fn runs(&self, check: Check) -> bool {
        !self.skipped.contains(&check)
    }

    /// The family's default check set, in order.
    pub fn run(&self) {
        if self.runs(Check::ArtifactIsAComponent) {
            self.assert_artifact_is_a_component();
        }
        if self.runs(Check::WorldConformance) {
            self.assert_world_conformance();
        }
        if self.runs(Check::Describe) {
            self.assert_describe_returns_a_download_client_descriptor();
        }
        if self.runs(Check::ProcessReachesHostServices) {
            self.assert_process_reaches_host_services_over_the_one_import();
        }
        if self.runs(Check::RefusedHostStaysInBand) {
            self.assert_a_refused_host_stays_in_band();
        }
        if self.runs(Check::AnotherFamilyIsAnInvocationError) {
            self.assert_another_family_is_an_invocation_error();
        }
    }

    /// The download-client host has no core-module backing, so a core wasm
    /// artifact is not a degraded plugin but an uninstallable one.
    pub fn assert_artifact_is_a_component(&self) {
        crate::assert_artifact_is_a_component(&self.wasm_path());
    }

    /// The exact check the host performs on install: the artifact compiles,
    /// every import it emits is satisfiable from WASI Preview 2 plus the
    /// world's `services` interface, and its exports match
    /// `scryer:download-client/download-client@1.0.0`.
    ///
    /// This is also the regression guard for the *import set*. The PDK links
    /// one crate against two different component contracts, and a family
    /// component that accidentally keeps a live `scryer:indexer/host` import
    /// compiles perfectly and then fails to instantiate under this host.
    pub fn assert_world_conformance(&self) {
        let engine = engine();
        assert_world(&engine, &load(&engine, &self.wasm_path()));
    }

    /// `describe` is a world export now, not a `main` writing to stdout: the
    /// host calls it directly and parses the returned bytes as a
    /// `PluginDescriptor`.
    pub fn assert_describe_returns_a_download_client_descriptor(&self) {
        let (mut store, plugin) = instantiate(&self.wasm_path(), self.refusing_script());
        let bytes = plugin.call_describe(&mut store).expect("call describe");
        let descriptor = descriptor_from(&bytes);

        assert_eq!(descriptor["id"], self.plugin_id);
        // `ProviderDescriptor` is internally tagged on `kind`, so the client
        // fields sit alongside it rather than under a nested key.
        assert_eq!(descriptor["provider"]["kind"], "download_client");
        assert_eq!(descriptor["provider"]["provider_type"], self.provider_type);
        for expectation in &self.descriptor {
            expectation.assert(&descriptor);
        }

        assert_describe_was_pure(&store.data().script);
    }

    /// The transport the component migration installs is an injected `fn`
    /// pointer, bound by the entry macro at the top of *both* exports because a
    /// component instance does not survive a call. This is the assertion that
    /// it is actually bound on the `process` path: the plugin's very first act
    /// is to read its configuration, and that has to cross
    /// `scryer:host/services@1.0.0`.
    pub fn assert_process_reaches_host_services_over_the_one_import(&self) {
        let (mut store, plugin) = instantiate(&self.wasm_path(), self.refusing_script());
        let _ = call_download_client(&mut store, &plugin, PluginDownloadClientCommand::ListQueue);

        let calls = &store.data().script.calls;
        assert!(
            calls.iter().any(|call| call.starts_with("config_get:")),
            "process must reach host services through the one import: {calls:?}"
        );
    }

    /// Capability availability is in-band. A host that refuses a service
    /// answers through the response, never through `host-error`, and the plugin
    /// must turn that into a well-formed command response — an `Ok` or a typed
    /// `PluginError`, but never a world-level `invocation-error` and never a
    /// trap. Otherwise the host loses the plugin's own diagnosis, and an
    /// unconfigured Scryer looks like a broken artifact.
    pub fn assert_a_refused_host_stays_in_band(&self) {
        let (mut store, plugin) = instantiate(&self.wasm_path(), self.refusing_script());
        let result =
            call_download_client(&mut store, &plugin, PluginDownloadClientCommand::ListQueue);
        assert!(
            matches!(result, PluginDownloadClientCommandResult::ListQueue(_)),
            "a refused host must still produce a typed list_queue result: {result:?}"
        );
    }

    /// The one thing that *is* a world-level `invocation-error`: an envelope
    /// this plugin cannot answer at all.
    pub fn assert_another_family_is_an_invocation_error(&self) {
        let (mut store, plugin) = instantiate(&self.wasm_path(), self.refusing_script());
        let request = serde_json::to_vec(&PluginCommandRequest::new(PluginCommand::Subtitle(
            PluginSubtitleCommand::ValidateConfig(SubtitlePluginValidateConfigRequest::default()),
        )))
        .expect("encode a subtitle envelope");

        let outcome = plugin
            .call_process(&mut store, &request)
            .expect("process call itself succeeds");
        assert!(
            outcome.is_err(),
            "a subtitle command must not produce a download-client response"
        );
    }
}

#[cfg(test)]
mod tests {
    use scryer_plugin_sdk::PluginErrorCode;

    use super::*;

    #[test]
    fn a_component_that_imports_the_payload_of_an_add_is_driven() {
        let wasm = crate::held::tests::held_world("download_client_v1_1");
        let engine = engine();
        let component = load(&engine, &wasm);
        assert!(imports(&component, PAYLOAD));
        assert_world(&engine, &component);

        let (mut store, plugin) = instantiate(&wasm, Script::default());
        let descriptor = descriptor_from(&plugin.call_describe(&mut store).unwrap());
        assert_eq!(descriptor["id"], "held-download-client");
        let result =
            call_download_client(&mut store, &plugin, PluginDownloadClientCommand::ListQueue);
        let PluginDownloadClientCommandResult::ListQueue(PluginResult::Err(error)) = result else {
            panic!("{result:?}");
        };
        assert_eq!(error.code, PluginErrorCode::Unsupported);
    }
}
