//! Shared plumbing for the `scryer:lists/list-provider@1.1.0` plugins.
//!
//! Everything here is provider-neutral: error shaping that the host's failure
//! classes understand ([`error`]), one HTTP seam that leaves a list on the host
//! and that tests can replace ([`http`]), item keys and external ids ([`ids`]),
//! RSS and Atom parsing ([`feed`]), and paging plus fingerprints ([`page`]).

pub mod error;
pub mod feed;
pub mod http;
pub mod ids;
pub mod page;
#[cfg(feature = "testing")]
pub mod testing;

pub use scryer_plugin_pdk as pdk;
pub use scryer_plugin_sdk as sdk;
