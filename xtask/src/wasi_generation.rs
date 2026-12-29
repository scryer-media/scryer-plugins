//! What differs between WASI generations when a component is run here.
//!
//! A component imports the WASI interfaces of the target it was built for. Each
//! generation has one function that registers them on a linker; everything else
//! about running a component is the same for all of them.

use std::fmt;

use anyhow::{Result, anyhow};
use wasmtime::component::Linker;
use wasmtime_wasi::WasiView;

use crate::catalog_compatibility::WasiTarget;

/// Why this tool cannot run a component built for a target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WasiGenerationError {
    /// The target produces core modules, never components.
    NoComponents { target: WasiTarget },
}

impl fmt::Display for WasiGenerationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoComponents { target } => write!(formatter, "{target} has no components"),
        }
    }
}

impl std::error::Error for WasiGenerationError {}

/// Register the WASI imports of a component built for `target`.
pub(crate) fn add_to_linker<T: WasiView + 'static>(
    linker: &mut Linker<T>,
    target: WasiTarget,
) -> Result<()> {
    match target {
        WasiTarget::Wasip1 => Err(WasiGenerationError::NoComponents { target }.into()),
        WasiTarget::Wasip2 => add_preview2(linker),
        WasiTarget::Wasip3 => add_preview3(linker),
    }
}

fn add_preview2<T: WasiView + 'static>(linker: &mut Linker<T>) -> Result<()> {
    wasmtime_wasi::p2::add_to_linker_async(linker)
        .map_err(|error| anyhow!("register WASI Preview 2: {error:#}"))
}

/// A Preview 3 component may import Preview 2 interfaces as well: its C library
/// and the crates linked into it can still name them. The two generations have
/// different interface versions, so they share a linker.
fn add_preview3<T: WasiView + 'static>(linker: &mut Linker<T>) -> Result<()> {
    add_preview2(linker)?;
    wasmtime_wasi::p3::add_to_linker(linker)
        .map_err(|error| anyhow!("register WASI Preview 3: {error:#}"))
}
