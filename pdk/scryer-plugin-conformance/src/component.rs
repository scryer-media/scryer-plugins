//! Running a component of a family whose `process` is synchronous in its first
//! contract and an `async func` in the one that holds payloads on the host.
//! Both are driven the same way, on the store's concurrent scheduler.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use wasmtime::component::{Component, ComponentType, Lift, Linker, TypedFunc};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi::runtime::in_tokio;

/// The one error a family world itself can answer `process` with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ComponentType, Lift)]
#[component(enum)]
#[repr(u8)]
pub enum InvocationError {
    #[component(name = "failed")]
    Failed,
    #[component(name = "cancelled")]
    Cancelled,
    #[component(name = "invalid-response")]
    InvalidResponse,
}

type Processed = (Result<Vec<u8>, InvocationError>,);

/// An instantiated component and the two exports every family has.
pub struct FamilyComponent {
    describe: TypedFunc<(), (Vec<u8>,)>,
    process: TypedFunc<(Vec<u8>,), Processed>,
}

impl FamilyComponent {
    pub(crate) fn instantiate<T: Send>(
        store: &mut Store<T>,
        component: &Component,
        linker: &Linker<T>,
    ) -> wasmtime::Result<Self> {
        let instance = in_tokio(linker.instantiate_async(&mut *store, component))?;
        Ok(Self {
            describe: instance.get_typed_func(&mut *store, "describe")?,
            process: instance.get_typed_func(&mut *store, "process")?,
        })
    }

    pub fn call_describe<T: Send>(&self, store: &mut Store<T>) -> wasmtime::Result<Vec<u8>> {
        let describe = self.describe;
        let (descriptor,) =
            in_tokio(store.run_concurrent(async move |accessor| {
                describe.call_concurrent(accessor, ()).await
            }))??;
        Ok(descriptor)
    }

    pub fn call_process<T: Send>(
        &self,
        store: &mut Store<T>,
        request: &[u8],
    ) -> wasmtime::Result<Result<Vec<u8>, InvocationError>> {
        let process = self.process;
        let request = request.to_vec();
        let (answer,) = in_tokio(store.run_concurrent(async move |accessor| {
            process.call_concurrent(accessor, (request,)).await
        }))??;
        Ok(answer)
    }
}

/// The engine that takes components with an `async func` export. One per test
/// binary, so a component compiled for one case serves every other.
pub(crate) fn engine() -> Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let mut config = Config::new();
            config.wasm_component_model(true);
            config.wasm_component_model_async(true);
            Engine::new(&config).expect("build the component engine")
        })
        .clone()
}

/// Whether the component imports `interface`, which tells the contract it was
/// built against.
pub(crate) fn imports(component: &Component, interface: &str) -> bool {
    component
        .component_type()
        .imports(component.engine())
        .any(|(name, _)| name == interface)
}

/// The artifact a compiled component was read from: its path, size and
/// modification time, so a rebuilt file is compiled again.
type Artifact = (PathBuf, u64, Option<SystemTime>);

/// Compile the component, once per artifact. A conformance file instantiates
/// its plugin for every case, and compiling is by far the slowest step. The
/// lock is held while compiling so tests running side by side share one
/// compilation instead of each starting their own.
pub(crate) fn load(engine: &Engine, wasm_path: &Path) -> Component {
    static COMPILED: OnceLock<Mutex<HashMap<Artifact, Component>>> = OnceLock::new();
    let metadata = std::fs::metadata(wasm_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", wasm_path.display()));
    let artifact = (
        wasm_path.to_path_buf(),
        metadata.len(),
        metadata.modified().ok(),
    );
    let mut compiled = COMPILED
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(component) = compiled.get(&artifact) {
        return component.clone();
    }
    let component = Component::from_file(engine, wasm_path)
        .unwrap_or_else(|error| panic!("compile {}: {error:#}", wasm_path.display()));
    compiled.insert(artifact, component.clone());
    component
}
