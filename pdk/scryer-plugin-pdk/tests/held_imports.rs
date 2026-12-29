//! The host refuses a component whose descriptor declares `host_held_payload`
//! when the component does not import the payload interface, and the other way
//! round. The entry macros declare it; these tests build a component with each
//! of them, the way a plugin is built, and read its imports.
//!
//! Needs the [`TARGET`] target.
#![cfg(feature = "payload")]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use wasmparser::{Parser, Payload};

/// The target plugins are built for.
const TARGET: &str = "wasm32-wasip2";

const HELD: &str = "scryer:payload/held@1.0.0";

/// The examples, built once with the profile plugins are released with.
fn components() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| {
        let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("held-imports");
        let status = Command::new(env!("CARGO"))
            .args(["build", "--locked", "--release", "--features", "payload"])
            .args(["--examples", "--target", TARGET])
            .args(["--config", "profile.release.lto=\"fat\""])
            .args(["--config", "profile.release.strip=true"])
            .args(["--config", "profile.release.panic=\"abort\""])
            .arg("--manifest-path")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&target)
            .status()
            .expect("cargo runs");
        assert!(status.success(), "the example components do not build");
        target.join(TARGET).join("release/examples")
    })
}

/// The interfaces the component itself imports, WASI aside.
fn scryer_imports(example: &str) -> BTreeSet<String> {
    let bytes = std::fs::read(components().join(format!("{example}.wasm"))).expect("a component");
    let mut depth = 0_u32;
    let mut imports = BTreeSet::new();
    for payload in Parser::new(0).parse_all(&bytes) {
        match payload.expect("a valid component") {
            Payload::ModuleSection { .. } | Payload::ComponentSection { .. } => depth += 1,
            Payload::End(_) => depth = depth.saturating_sub(1),
            Payload::ComponentImportSection(section) if depth == 0 => {
                for import in section {
                    let name = import.expect("an import").name.name;
                    if name.starts_with("scryer:") {
                        imports.insert(name.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    imports
}

fn imports(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(ToString::to_string).collect()
}

#[test]
fn an_indexer_1_2_keeps_the_payload_import() {
    assert_eq!(
        scryer_imports("held_indexer"),
        imports(&["scryer:indexer/host@1.1.0", HELD])
    );
}

#[test]
fn a_subtitle_1_2_keeps_the_payload_import() {
    let found = scryer_imports("held_subtitle");
    assert!(found.contains(HELD), "{found:?}");
    assert!(
        found.is_subset(&imports(&[
            "scryer:host/services@1.0.0",
            "scryer:runtime/host@1.0.0",
            "scryer:payload/archive@1.0.0",
            HELD,
        ])),
        "{found:?}"
    );
}

#[test]
fn a_list_1_1_keeps_the_payload_import() {
    let found = scryer_imports("held_list");
    assert!(found.contains(HELD), "{found:?}");
    assert!(
        found.is_subset(&imports(&[
            "scryer:host/services@1.0.0",
            "scryer:runtime/host@1.0.0",
            HELD,
        ])),
        "{found:?}"
    );
}

#[test]
fn a_notification_1_1_keeps_the_payload_import() {
    let found = scryer_imports("held_notification");
    assert!(found.contains(HELD), "{found:?}");
    assert!(
        found.is_subset(&imports(&["scryer:host/services@1.0.0", HELD])),
        "{found:?}"
    );
}

#[test]
fn an_archive_1_2_keeps_the_payload_import() {
    assert_eq!(scryer_imports("held_archive"), imports(&[HELD]));
}

/// Neither the feature nor code that asks for payloads adds the import to a
/// component of an older contract.
#[test]
fn an_older_contract_never_gains_the_payload_import() {
    let found = scryer_imports("held_shared_code");
    assert!(
        found.is_subset(&imports(&[
            "scryer:host/services@1.0.0",
            "scryer:runtime/host@1.0.0",
        ])),
        "{found:?}"
    );
}
