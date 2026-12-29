//! Conformance against the real Scryer host, run on the RELEASE artifact.
//!
//! This suite exists because the plugin's contract is not "these functions
//! behave" but "this exact `.wasm` runs under Scryer's archive host". It
//! therefore builds the shipping component and drives it the
//! way `crates/scryer-plugins/src/wasmtime_host/archive_component_host.rs`
//! does: the world is linked as `scryer:archive/archive-extractor@1.3.0`, the
//! `crypto` interface is served by the same AES-CBC and CRC cores the host
//! uses, `scryer:payload/held` answers `not-available`, WASI comes
//! from the linker, and the sandbox is exactly the host's — a read-only source
//! preopen, a writable output preopen, and a private `TMPDIR` scratch dir.
//!
//! A mismatch here means the artifact would fail in production, which is the
//! only failure mode this file is trying to catch.

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use lzma_turbo::{LzmaEncProps, XzWriter};
use par2_rs::{BlockSizing, Par2Creator, Par2CreatorOptions, RecoveryAmount};
use scryer_plugin_sdk::{
    ArchivePluginFormat, ArchivePluginOperation, ArchivePluginProcessRequest,
    ArchivePluginProcessResponse, ArchivePluginStatus,
};
use wasmtime::component::types::ComponentItem;
use wasmtime::component::{Accessor, Component, HasSelf, Instance, Linker, ResourceTable, Val};
use wasmtime::{Config, Engine, Store, Trap};
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

mod archive_world {
    wasmtime::component::bindgen!({
        world: "scryer:archive/archive-extractor@1.3.0",
        path: [
            "../../pdk/scryer-plugin-pdk/wit/payload-v1.0.0",
            "../../pdk/scryer-plugin-pdk/wit/archive-v1.1.0",
            "../../pdk/scryer-plugin-pdk/wit/archive-v1.3.0",
        ],
        // `process` and `held.http` are `async func`s, and a store that has one
        // refuses the blocking entry points.
        exports: { default: async },
    });
}

use archive_world::ArchiveExtractor;
use archive_world::scryer::archive1_1_0::crypto::{
    AesError, CrcAlgorithm, CrcError, Host as CryptoHost,
};
use archive_world::scryer::payload::held;

/// The host's fixed guest paths (`crates/scryer-plugins/src/archive_adapter.rs`)
/// and its scratch mount (`wasmtime_host/sandbox.rs`).
const GUEST_SOURCE_ROOT: &str = "/scryer/source";
const GUEST_OUTPUT_ROOT: &str = "/scryer/output";
const GUEST_SCRATCH_ROOT: &str = "/tmp";
const RAR_PASSWORD: &str = "testpass123";
const RAR4_HP_PASSWORD: &str = "secretpass";
const SEVENZ_PASSWORD: &str = "sevenz-pass-42";
const ZIP_PASSWORD: &str = "zip-pass-42";

static AES_CALLS: AtomicUsize = AtomicUsize::new(0);
static CRC_CALLS: AtomicUsize = AtomicUsize::new(0);
static CRC64_XZ_CALLS: AtomicUsize = AtomicUsize::new(0);

#[test]
fn archive_extraction_release_wasm_conforms_to_host_contract() {
    assert_plugin_conforms(WasiTarget::Wasip2);
}

/// The same suite over the plugin built for the next WASI generation.
#[test]
#[ignore = "the plugin does not ship for wasm32-wasip3"]
fn archive_extraction_built_for_wasip3_conforms_to_host_contract() {
    assert_plugin_conforms(WasiTarget::Wasip3);
}

fn assert_plugin_conforms(target: WasiTarget) {
    let artifact = archive_plugin(target);

    assert_artifact_is_a_component(&artifact);
    assert_world_conformance(&artifact);
    assert_describe_returns_descriptor(&artifact);
    assert_plain_rar4_extracts(&artifact);
    assert_rar5_multivolume_extracts(&artifact);
    assert_encrypted_rars_use_the_crypto_import(&artifact);
    assert_sevenz_extracts(&artifact);
    assert_sevenz_rejects_unsafe_paths(&artifact);
    assert_sevenz_rejects_duplicate_paths(&artifact);
    assert_encrypted_sevenz_uses_the_crypto_import(&artifact);
    assert_data_only_encrypted_sevenz_password_states(&artifact);
    assert_xz_extracts(&artifact);
    assert_zip_extracts(&artifact);
    assert_encrypted_zip_password_states(&artifact);
    assert_zip_path_escape_is_rejected(&artifact);
    assert_zip_header_inconsistency_is_rejected_before_writes(&artifact);
    assert_split_archives_are_joined(&artifact);
    assert_par2_repairs_a_damaged_archive_before_extracting(&artifact);
    assert_par2_emits_repaired_plain_files(&artifact);
    assert_par2_reports_misnamed_plain_sources(&artifact);
    assert_par2_reports_misnamed_archive_sources(&artifact);
    #[cfg(unix)]
    assert_par2_rejects_ambiguous_recovery_names(&artifact);
    #[cfg(unix)]
    assert_par2_rejects_recovery_symlinks(&artifact);
    assert_par2_unrepairable_damage_fails(&artifact);
    assert_inspect_without_a_recovery_set_is_unsupported(&artifact);
    assert_request_path_escape_is_rejected(&artifact);
}

/// A component of contract 1.3 uses its directories on both WASI generations,
/// with the same result: its `process` may wait for a file, which a Preview 3
/// component has to do.
#[test]
fn an_archive_1_3_component_reads_and_writes_files_on_both_wasi_generations() {
    // More than one read of the component, so that it waits more than once.
    let input = "one line of the input file\n".repeat(2_000);
    let expected = "ONE LINE OF THE INPUT FILE\n".repeat(2_000);

    for target in [WasiTarget::Wasip2, WasiTarget::Wasip3] {
        let artifact = example_component("archive_v1_3", target);
        assert_artifact_is_a_component(&artifact);
        assert_world_conformance(&artifact);

        let source = tempfile::tempdir().expect("create source dir");
        fs::write(source.path().join("input.txt"), &input).expect("write the input");
        let output = tempfile::tempdir().expect("create output dir");
        let response = extract_archive(
            &artifact,
            source.path(),
            output.path(),
            "input.txt",
            ArchivePluginFormat::Zip,
            None,
        );

        let target = target.as_str();
        assert_eq!(
            response.status,
            ArchivePluginStatus::Ok,
            "{target}: {:?}",
            response.message
        );
        assert_eq!(response.expanded_bytes, Some(54_000), "{target}");
        let files: Vec<_> = response
            .files
            .iter()
            .map(|file| (file.relative_path.as_str(), file.size))
            .collect();
        assert_eq!(files, [("upper.txt", Some(54_000))], "{target}");
        assert_eq!(
            fs::read_to_string(output.path().join("upper.txt")).expect("read the output"),
            expected,
            "{target}"
        );
        assert_eq!(
            fs::read_to_string(source.path().join("input.txt")).expect("read the input"),
            input,
            "{target}"
        );
    }
}

/// Contract 1.2's `process` is a plain function, which may not wait. Reading a
/// file waits on Preview 3 and not on Preview 2, so only the Preview 2 build of
/// a 1.2 component can use its directories.
#[test]
fn an_archive_1_2_component_reads_files_on_wasip2_only() {
    let source = tempfile::tempdir().expect("create source dir");
    fs::write(source.path().join("input.txt"), b"twelve bytes").expect("write the input");
    let output = tempfile::tempdir().expect("create output dir");
    let process = |target| {
        let artifact = example_component("archive_v1_2", target);
        let (mut store, instance) = instance(&artifact, source.path(), output.path());
        let process = instance
            .get_func(&mut store, "process")
            .expect("the component exports `process`");
        assert!(!process.ty(&store).async_(), "`process` of 1.2 is plain");
        let request = serde_json::to_vec(&ArchivePluginProcessRequest {
            operation: ArchivePluginOperation::ExtractArchive {
                archive_path: format!("{GUEST_SOURCE_ROOT}/input.txt"),
                output_dir: GUEST_OUTPUT_ROOT.to_string(),
                format: ArchivePluginFormat::Zip,
                password: None,
            },
        })
        .expect("serialize archive request");
        let request = Val::List(request.into_iter().map(Val::U8).collect());
        let mut answer = [Val::Bool(false)];
        runtime()
            .block_on(process.call_async(&mut store, &[request], &mut answer))
            .map(|()| answer)
    };

    let [Val::Result(Ok(Some(answer)))] = process(WasiTarget::Wasip2).expect("no trap") else {
        panic!("the Preview 2 component reported an error");
    };
    let Val::List(bytes) = *answer else {
        panic!("the answer is a list of bytes");
    };
    let bytes: Vec<u8> = bytes
        .into_iter()
        .map(|byte| match byte {
            Val::U8(byte) => byte,
            other => panic!("expected a byte, got {other:?}"),
        })
        .collect();
    let response: ArchivePluginProcessResponse =
        serde_json::from_slice(&bytes).expect("decode the response");
    assert_eq!(response.status, ArchivePluginStatus::Ok);
    assert_eq!(response.expanded_bytes, Some(12));

    let error = process(WasiTarget::Wasip3).expect_err("a plain function may not wait");
    assert_eq!(
        error.downcast_ref::<Trap>(),
        Some(&Trap::CannotBlockSyncTask),
        "{error:?}"
    );
}

// ---------------------------------------------------------------------------
// Artifact shape
// ---------------------------------------------------------------------------

/// The host removed the core-module archive backing outright, so a core wasm
/// artifact is not a degraded plugin but an uninstallable one. Check the
/// component preamble directly rather than inferring it from a link failure.
fn assert_artifact_is_a_component(artifact: &Artifact) {
    let bytes = fs::read(&artifact.path).expect("read archive plugin wasm");
    assert!(
        bytes.starts_with(b"\0asm\r\0\x01\0"),
        "the release artifact must be a WebAssembly component, not a core module"
    );
}

/// The exact check `validate_archive_component` performs on install: the
/// artifact compiles, every import the guest emits is satisfiable from its WASI
/// generation plus the world's `crypto` and `scryer:payload/held` interfaces,
/// and its exports match `scryer:archive/archive-extractor@1.3.0`. The host
/// tells 1.2 from 1.1 by the payload import and 1.3 from 1.2 by the type of
/// `process`, so both have to be in the artifact.
fn assert_world_conformance(artifact: &Artifact) {
    let engine = engine();
    let component = compiled(&engine, &artifact.path);
    let linker = linker(&engine, artifact.target);
    linker
        .instantiate_pre(&component)
        .and_then(archive_world::ArchiveExtractorPre::new)
        .expect("the artifact must satisfy scryer:archive/archive-extractor@1.3.0");
    assert!(
        component
            .component_type()
            .imports(&engine)
            .any(|(name, _)| name == "scryer:payload/held@1.0.0"),
        "the artifact must import the payload interface of the world"
    );
    let process = component
        .component_type()
        .exports(&engine)
        .find(|(name, _)| *name == "process")
        .map(|(_, export)| export.ty);
    let Some(ComponentItem::ComponentFunc(process)) = process else {
        panic!("the artifact has no `process` function");
    };
    assert!(process.async_(), "`process` must be an async function");
}

/// `describe` is a world export now, not an argv-driven stdout dump: the host
/// calls it directly and parses the returned bytes as a `PluginDescriptor`.
fn assert_describe_returns_descriptor(artifact: &Artifact) {
    let source = tempfile::tempdir().expect("create describe source dir");
    let output = tempfile::tempdir().expect("create describe output dir");
    let (mut store, plugin) = instantiate(artifact, source.path(), output.path());
    let bytes = runtime()
        .block_on(plugin.call_describe(&mut store))
        .expect("call describe");

    let descriptor: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        panic!(
            "describe did not return valid JSON ({error}): {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    assert_eq!(
        descriptor.get("id").and_then(|id| id.as_str()),
        Some("archive-extraction"),
        "unexpected descriptor id: {descriptor}"
    );
    assert_eq!(
        descriptor
            .pointer("/provider/capabilities/enforced_limits")
            .and_then(|value| value.as_bool()),
        Some(true),
        "extractor must advertise its resource ceilings"
    );
    assert_eq!(
        descriptor
            .pointer("/provider/capabilities/host_held_payload")
            .and_then(|value| value.as_bool()),
        Some(true),
        "extractor must declare the payload interface it imports"
    );
    let formats = descriptor
        .pointer("/provider/capabilities/formats")
        .and_then(|formats| formats.as_array())
        .unwrap_or_else(|| panic!("descriptor did not include archive formats: {descriptor}"));
    for format in ["rar", "zip", "7z", "xz"] {
        assert!(
            formats.iter().any(|value| value.as_str() == Some(format)),
            "descriptor did not advertise {format}: {descriptor}"
        );
    }
}

// ---------------------------------------------------------------------------
// Extraction
// ---------------------------------------------------------------------------

fn assert_plain_rar4_extracts(artifact: &Artifact) {
    let source = stage_files(&[fixture_path("plain-rar4/rar4_multifile_lz.rar")]);
    let output = tempfile::tempdir().expect("create plain RAR4 output dir");
    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "rar4_multifile_lz.rar",
        ArchivePluginFormat::Rar,
        None,
    );

    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "RAR4: {:?}",
        response.message
    );
    assert_eq!(response.files.len(), 3, "RAR4 should extract every member");
    assert_response_files_are_byte_correct(&response, output.path(), "RAR4");
}

/// The multi-volume RAR5 fixture ships beside its real recovery set, so this
/// also covers the healthy PAR2 path: verification passes, nothing is staged,
/// and the archive to open is resolved out of the PAR2 metadata.
fn assert_rar5_multivolume_extracts(artifact: &Artifact) {
    let source = stage_files(&par2_fixture_files());
    let output = tempfile::tempdir().expect("create RAR5 output dir");
    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "fixture_rar5_lz_plain.part1.rar",
        ArchivePluginFormat::Rar,
        None,
    );

    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "RAR5: {:?}",
        response.message
    );
    assert_eq!(
        response.files.len(),
        1,
        "RAR5 should produce one assembled member"
    );
    assert_eq!(response.expanded_bytes, Some(1_109_271));
    assert_response_files_are_byte_correct(&response, output.path(), "RAR5");
}

/// Encrypted RAR is the only reason the world imports `crypto` at all, so this
/// asserts the imports were genuinely reached — a guest that quietly fell back
/// to in-wasm AES would still decrypt correctly and would still be wrong.
fn assert_encrypted_rars_use_the_crypto_import(artifact: &Artifact) {
    let source = stage_files(&[
        fixture_path("rar/rar4_enc_store.rar"),
        fixture_path("rar/rar5_enc_lz.rar"),
        fixture_path("rar/rar4_hp_store.rar"),
    ]);
    let before = host_call_counts();
    assert_encrypted_rar4_password_states(artifact, source.path());
    assert_header_encrypted_rar4_password_states(artifact, source.path());
    assert_encrypted_rar5_password_states(artifact, source.path());
    let after = host_call_counts();

    assert!(
        after.aes > before.aes,
        "encrypted RAR fixtures did not call the crypto aes-cbc-decrypt import"
    );
    assert!(
        after.crc > before.crc,
        "encrypted RAR fixtures did not call the crypto crc32 import"
    );
}

fn assert_encrypted_rar4_password_states(artifact: &Artifact, source: &Path) {
    let archive = "rar4_enc_store.rar";
    let missing_output = tempfile::tempdir().expect("create no-password RAR4 output dir");
    let missing = extract_archive(
        artifact,
        source,
        missing_output.path(),
        archive,
        ArchivePluginFormat::Rar,
        None,
    );
    assert_eq!(missing.status, ArchivePluginStatus::PasswordRequired);

    let wrong_output = tempfile::tempdir().expect("create wrong-password RAR4 output dir");
    let wrong = extract_archive(
        artifact,
        source,
        wrong_output.path(),
        archive,
        ArchivePluginFormat::Rar,
        Some("not-the-password"),
    );
    // RAR4 has no password check value: the wrong key shows up as a data CRC
    // mismatch, which with a password supplied is a wrong password.
    assert_eq!(
        wrong.status,
        ArchivePluginStatus::PasswordInvalid,
        "RAR4 wrong password: {:?}",
        wrong.message
    );

    let output = tempfile::tempdir().expect("create RAR4 output dir");
    let correct = extract_archive(
        artifact,
        source,
        output.path(),
        archive,
        ArchivePluginFormat::Rar,
        Some(RAR_PASSWORD),
    );
    assert_eq!(
        correct.status,
        ArchivePluginStatus::Ok,
        "RAR4: {:?}",
        correct.message
    );
    assert_response_contains_file_bytes(
        &correct,
        output.path(),
        &fs::read(fixture_path("rar/small.txt")).expect("read RAR4 plaintext"),
        "encrypted RAR4",
    );
}

/// `rar -hp` on RAR4: the headers are encrypted too, so a wrong key is
/// caught while reading the member list rather than while unpacking it.
fn assert_header_encrypted_rar4_password_states(artifact: &Artifact, source: &Path) {
    let archive = "rar4_hp_store.rar";
    let missing_output = tempfile::tempdir().expect("create no-password RAR4 -hp output dir");
    let missing = extract_archive(
        artifact,
        source,
        missing_output.path(),
        archive,
        ArchivePluginFormat::Rar,
        None,
    );
    assert_eq!(
        missing.status,
        ArchivePluginStatus::PasswordRequired,
        "RAR4 -hp without a password: {:?}",
        missing.message
    );

    let wrong_output = tempfile::tempdir().expect("create wrong-password RAR4 -hp output dir");
    let wrong = extract_archive(
        artifact,
        source,
        wrong_output.path(),
        archive,
        ArchivePluginFormat::Rar,
        Some("not-the-password"),
    );
    assert_eq!(
        wrong.status,
        ArchivePluginStatus::PasswordInvalid,
        "RAR4 -hp wrong password: {:?}",
        wrong.message
    );
    assert!(wrong.files.is_empty());

    let output = tempfile::tempdir().expect("create RAR4 -hp output dir");
    let correct = extract_archive(
        artifact,
        source,
        output.path(),
        archive,
        ArchivePluginFormat::Rar,
        Some(RAR4_HP_PASSWORD),
    );
    assert_eq!(
        correct.status,
        ArchivePluginStatus::Ok,
        "RAR4 -hp: {:?}",
        correct.message
    );
    assert_response_contains_file_bytes(
        &correct,
        output.path(),
        b"This is a test file for RAR4 header encryption.\n",
        "header-encrypted RAR4",
    );
}

fn assert_encrypted_rar5_password_states(artifact: &Artifact, source: &Path) {
    let archive = "rar5_enc_lz.rar";
    let missing_output = tempfile::tempdir().expect("create no-password RAR5 output dir");
    let missing = extract_archive(
        artifact,
        source,
        missing_output.path(),
        archive,
        ArchivePluginFormat::Rar,
        None,
    );
    assert_eq!(missing.status, ArchivePluginStatus::PasswordRequired);

    let wrong_output = tempfile::tempdir().expect("create wrong-password RAR5 output dir");
    let wrong = extract_archive(
        artifact,
        source,
        wrong_output.path(),
        archive,
        ArchivePluginFormat::Rar,
        Some("not-the-password"),
    );
    assert_eq!(wrong.status, ArchivePluginStatus::PasswordInvalid);

    let output = tempfile::tempdir().expect("create RAR5 output dir");
    let correct = extract_archive(
        artifact,
        source,
        output.path(),
        archive,
        ArchivePluginFormat::Rar,
        Some(RAR_PASSWORD),
    );
    assert_eq!(
        correct.status,
        ArchivePluginStatus::Ok,
        "RAR5: {:?}",
        correct.message
    );
    assert_response_contains_file_bytes(
        &correct,
        output.path(),
        &fs::read(fixture_path("rar/compressible.txt")).expect("read RAR5 plaintext"),
        "encrypted RAR5",
    );
}

fn assert_zip_extracts(artifact: &Artifact) {
    let source = tempfile::tempdir().expect("create ZIP source dir");
    let output = tempfile::tempdir().expect("create ZIP output dir");
    create_zip_fixture(
        &source.path().join("sample.zip"),
        "nested/hello.txt",
        b"hello from zip\n",
    );

    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "sample.zip",
        ArchivePluginFormat::Zip,
        None,
    );

    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "ZIP extract failed: {:?}",
        response.message
    );
    assert_response_contains_file_bytes(&response, output.path(), b"hello from zip\n", "ZIP");

    // The host passes a download's password along without knowing whether
    // the archive needs one; a plain archive ignores it.
    let output = tempfile::tempdir().expect("create password ZIP output dir");
    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "sample.zip",
        ArchivePluginFormat::Zip,
        Some("unneeded-password"),
    );
    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "plain ZIP with a password: {:?}",
        response.message
    );
    assert_response_contains_file_bytes(&response, output.path(), b"hello from zip\n", "ZIP");
}

/// WinZip AES and ZipCrypto decrypt inside the guest (the zip crate's own
/// ciphers), so this is the artifact's only proof that they were built in.
fn assert_encrypted_zip_password_states(artifact: &Artifact) {
    use zip::AesMode;
    use zip::unstable::write::FileOptionsExt;

    let payload = b"hello from encrypted zip\n";
    for (label, mode) in [
        ("AES-128", Some(AesMode::Aes128)),
        ("AES-192", Some(AesMode::Aes192)),
        ("AES-256", Some(AesMode::Aes256)),
        ("ZipCrypto", None),
    ] {
        let source = tempfile::tempdir().expect("create encrypted ZIP source dir");
        let file = fs::File::create(source.path().join("encrypted.zip"))
            .expect("create encrypted ZIP fixture");
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let options = match mode {
            Some(mode) => options.with_aes_encryption(mode, ZIP_PASSWORD),
            None => options
                .with_deprecated_encryption(ZIP_PASSWORD.as_bytes())
                .expect("enable ZipCrypto"),
        };
        zip.start_file("secret.txt", options)
            .expect("start encrypted ZIP entry");
        zip.write_all(payload).expect("write encrypted ZIP payload");
        zip.finish().expect("finish encrypted ZIP fixture");

        for (password, expected) in [
            (None, ArchivePluginStatus::PasswordRequired),
            (
                Some("not-the-password"),
                ArchivePluginStatus::PasswordInvalid,
            ),
        ] {
            let output = tempfile::tempdir().expect("create encrypted ZIP output dir");
            let response = extract_archive(
                artifact,
                source.path(),
                output.path(),
                "encrypted.zip",
                ArchivePluginFormat::Zip,
                password,
            );
            assert_eq!(
                response.status, expected,
                "{label} ZIP with {password:?}: {:?}",
                response.message
            );
            assert!(response.files.is_empty());
            assert!(!output.path().join("secret.txt").exists());
        }

        let output = tempfile::tempdir().expect("create encrypted ZIP output dir");
        let response = extract_archive(
            artifact,
            source.path(),
            output.path(),
            "encrypted.zip",
            ArchivePluginFormat::Zip,
            Some(ZIP_PASSWORD),
        );
        assert_eq!(
            response.status,
            ArchivePluginStatus::Ok,
            "{label} ZIP: {:?}",
            response.message
        );
        assert_response_contains_file_bytes(&response, output.path(), payload, label);
    }
}

fn assert_zip_header_inconsistency_is_rejected_before_writes(artifact: &Artifact) {
    let source = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for name in ["existing.mkv", "blocked.exe"] {
        writer
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"untrusted fixture bytes").unwrap();
    }
    let mut bytes = writer.finish().unwrap().into_inner();
    let header = bytes
        .windows(4)
        .rposition(|signature| signature == b"PK\x01\x02")
        .unwrap();
    bytes[header + 46..header + 57].copy_from_slice(b"allowed.mkv");
    fs::write(source.path().join("cloaked.zip"), bytes).unwrap();
    fs::write(
        output.path().join("existing.mkv"),
        b"preserve existing bytes",
    )
    .unwrap();

    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "cloaked.zip",
        ArchivePluginFormat::Zip,
        None,
    );

    assert_eq!(response.status, ArchivePluginStatus::Failed, "{response:?}");
    assert_eq!(response.error_code.as_deref(), Some("read_zip"));
    assert!(response.files.is_empty());
    assert_eq!(
        fs::read(output.path().join("existing.mkv")).unwrap(),
        b"preserve existing bytes"
    );
    assert!(!output.path().join("allowed.mkv").exists());
    assert!(!output.path().join("blocked.exe").exists());
}

fn assert_zip_path_escape_is_rejected(artifact: &Artifact) {
    let source = tempfile::tempdir().expect("create unsafe ZIP source dir");
    let output = tempfile::tempdir().expect("create unsafe ZIP output dir");
    create_zip_fixture(&source.path().join("evil.zip"), "../escape.txt", b"pwned");

    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "evil.zip",
        ArchivePluginFormat::Zip,
        None,
    );

    assert_eq!(response.status, ArchivePluginStatus::Failed);
    assert_eq!(response.error_code.as_deref(), Some("unsafe_path"));
    let output_parent = output.path().parent().expect("temp output has a parent");
    assert!(!output_parent.join("escape.txt").exists());
    assert!(!output.path().join("escape.txt").exists());
}

/// Byte-split sets are read in place through the READ-ONLY source preopen:
/// the guest has to list the directory for the later parts and join them as
/// one stream, since there is nowhere writable beside them to join on disk.
fn assert_split_archives_are_joined(artifact: &Artifact) {
    let contents = deterministic_bytes(0x5B17_0001, 96 * 1024);
    let sevenz = tempfile::tempdir().expect("create split 7z fixture dir");
    let sevenz_path = sevenz.path().join("whole.7z");
    create_sevenz_fixture(&sevenz_path, "Example.Show.S01E01.mkv", &contents);
    let zip = tempfile::tempdir().expect("create split ZIP fixture dir");
    let zip_path = zip.path().join("whole.zip");
    create_zip_fixture_with_contents(&zip_path, "Example.Show.S01E01.mkv", &contents);

    for (whole, set_name, format) in [
        (
            &sevenz_path,
            "Example.Show.S01E01.7z",
            ArchivePluginFormat::SevenZip,
        ),
        (
            &zip_path,
            "Example.Show.S01E01.zip",
            ArchivePluginFormat::Zip,
        ),
        (
            &zip_path,
            "Example.Show.S01E01",
            ArchivePluginFormat::SevenZip,
        ),
    ] {
        let source = tempfile::tempdir().expect("create split source dir");
        split_file_into(whole, source.path(), set_name, 3);
        let output = tempfile::tempdir().expect("create split output dir");
        let response = extract_archive(
            artifact,
            source.path(),
            output.path(),
            &format!("{set_name}.001"),
            format,
            None,
        );
        assert_eq!(
            response.status,
            ArchivePluginStatus::Ok,
            "split {set_name}: {:?}",
            response.message
        );
        assert_response_contains_file_bytes(&response, output.path(), &contents, set_name);
    }

    let source = tempfile::tempdir().expect("create gapped split source dir");
    let parts = split_file_into(&sevenz_path, source.path(), "Example.Show.S01E01.7z", 3);
    fs::remove_file(&parts[1]).expect("drop the middle part");
    let output = tempfile::tempdir().expect("create gapped split output dir");
    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "Example.Show.S01E01.7z.001",
        ArchivePluginFormat::SevenZip,
        None,
    );
    assert_eq!(response.status, ArchivePluginStatus::Failed);
    assert_eq!(
        response.error_code.as_deref(),
        Some("missing_volume"),
        "{:?}",
        response.message
    );
    assert!(
        response
            .message
            .as_deref()
            .is_some_and(|message| message.contains("Example.Show.S01E01.7z.002")),
        "{:?}",
        response.message
    );
}

fn assert_sevenz_extracts(artifact: &Artifact) {
    let source = tempfile::tempdir().expect("create 7z source dir");
    let output = tempfile::tempdir().expect("create 7z output dir");
    create_sevenz_fixture(
        &source.path().join("sample.7z"),
        "nested/hello.txt",
        b"hello from 7z\n",
    );

    let before = host_call_counts();
    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "sample.7z",
        ArchivePluginFormat::SevenZip,
        None,
    );
    let after = host_call_counts();

    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "7z extract failed: {:?}",
        response.message
    );
    assert_response_contains_file_bytes(&response, output.path(), b"hello from 7z\n", "7z");
    // sevenz-turbo checksums through lzma-turbo, whose `crc-host` delegates
    // the header and member CRC-32s to the import.
    assert!(
        after.crc > before.crc,
        "7z extraction did not call the crypto crc32 import"
    );

    // A password handed along for a plain archive is ignored.
    let output = tempfile::tempdir().expect("create password 7z output dir");
    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "sample.7z",
        ArchivePluginFormat::SevenZip,
        Some("unneeded-password"),
    );
    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "plain 7z with a password: {:?}",
        response.message
    );
    assert_response_contains_file_bytes(&response, output.path(), b"hello from 7z\n", "7z");
}

fn assert_sevenz_rejects_unsafe_paths(artifact: &Artifact) {
    for (archive_name, entry_name) in [
        ("traversal.7z", "../escape.txt"),
        ("backslash.7z", r"nested\escape.txt"),
    ] {
        let source = tempfile::tempdir().expect("create unsafe 7z source dir");
        let output = tempfile::tempdir().expect("create unsafe 7z output dir");
        create_sevenz_fixture(
            &source.path().join(archive_name),
            entry_name,
            b"unsafe 7z\n",
        );

        let response = extract_archive(
            artifact,
            source.path(),
            output.path(),
            archive_name,
            ArchivePluginFormat::SevenZip,
            None,
        );

        assert_eq!(
            response.status,
            ArchivePluginStatus::Failed,
            "unsafe 7z path was not rejected: {:?}",
            response.message
        );
        assert_eq!(response.error_code.as_deref(), Some("unsafe_path"));
    }
}

/// 7z AES goes through the same `crypto` import RAR does (sevenz-turbo's
/// `crypto-host`), so the guest carries no block cipher of its own. As with
/// RAR, the import count is the proof: an in-guest fallback would decrypt the
/// same bytes and still be wrong.
fn assert_encrypted_sevenz_uses_the_crypto_import(artifact: &Artifact) {
    let archive = "encrypted.7z";
    let payload = b"hello from encrypted 7z\n";
    let source = tempfile::tempdir().expect("create encrypted 7z source dir");
    create_encrypted_sevenz_fixture(
        &source.path().join(archive),
        "secret.txt",
        payload,
        SEVENZ_PASSWORD,
    );

    let missing_output = tempfile::tempdir().expect("create no-password 7z output dir");
    let missing = extract_archive(
        artifact,
        source.path(),
        missing_output.path(),
        archive,
        ArchivePluginFormat::SevenZip,
        None,
    );
    assert_eq!(
        missing.status,
        ArchivePluginStatus::PasswordRequired,
        "encrypted 7z without a password: {:?}",
        missing.message
    );

    let wrong_output = tempfile::tempdir().expect("create wrong-password 7z output dir");
    let wrong = extract_archive(
        artifact,
        source.path(),
        wrong_output.path(),
        archive,
        ArchivePluginFormat::SevenZip,
        Some("not-the-password"),
    );
    assert_eq!(
        wrong.status,
        ArchivePluginStatus::PasswordInvalid,
        "encrypted 7z with the wrong password: {:?}",
        wrong.message
    );
    assert!(wrong.files.is_empty());

    let before = host_call_counts();
    let output = tempfile::tempdir().expect("create encrypted 7z output dir");
    let correct = extract_archive(
        artifact,
        source.path(),
        output.path(),
        archive,
        ArchivePluginFormat::SevenZip,
        Some(SEVENZ_PASSWORD),
    );
    let after = host_call_counts();

    assert_eq!(
        correct.status,
        ArchivePluginStatus::Ok,
        "encrypted 7z: {:?}",
        correct.message
    );
    assert_response_contains_file_bytes(&correct, output.path(), payload, "encrypted 7z");
    assert!(
        after.aes > before.aes,
        "encrypted 7z did not call the crypto aes-cbc-decrypt import"
    );
}

/// The data encrypted behind a plain header: the entry list reads without a
/// key, so only the data's failure to decode tells a wrong key apart, and
/// nothing may be listed or left behind for it.
fn assert_data_only_encrypted_sevenz_password_states(artifact: &Artifact) {
    let archive = "data-only.7z";
    let payload = b"hello from data-only encrypted 7z\n";
    let source = tempfile::tempdir().expect("create data-only 7z source dir");
    create_encrypted_sevenz_fixture_with_header(
        &source.path().join(archive),
        "secret.txt",
        payload,
        SEVENZ_PASSWORD,
        false,
    );

    for (password, expected) in [
        (None, ArchivePluginStatus::PasswordRequired),
        (
            Some("not-the-password"),
            ArchivePluginStatus::PasswordInvalid,
        ),
    ] {
        let output = tempfile::tempdir().expect("create data-only 7z output dir");
        let response = extract_archive(
            artifact,
            source.path(),
            output.path(),
            archive,
            ArchivePluginFormat::SevenZip,
            password,
        );
        assert_eq!(
            response.status, expected,
            "data-only 7z with {password:?}: {:?}",
            response.message
        );
        assert!(response.files.is_empty());
        assert!(!output.path().join("secret.txt").exists());
    }

    let output = tempfile::tempdir().expect("create data-only 7z output dir");
    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        archive,
        ArchivePluginFormat::SevenZip,
        Some(SEVENZ_PASSWORD),
    );
    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "data-only 7z: {:?}",
        response.message
    );
    assert_response_contains_file_bytes(&response, output.path(), payload, "data-only 7z");
}

fn assert_sevenz_rejects_duplicate_paths(artifact: &Artifact) {
    let source = tempfile::tempdir().expect("create duplicate 7z source dir");
    let output = tempfile::tempdir().expect("create duplicate 7z output dir");
    create_sevenz_fixture_with_entries(
        &source.path().join("duplicate.7z"),
        &[
            ("nested/duplicate.txt", b"first".as_slice()),
            ("nested/duplicate.txt", b"second".as_slice()),
        ],
    );

    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "duplicate.7z",
        ArchivePluginFormat::SevenZip,
        None,
    );

    assert_eq!(
        response.status,
        ArchivePluginStatus::Failed,
        "duplicate 7z output path was not rejected: {:?}",
        response.message
    );
    assert_eq!(
        response.error_code.as_deref(),
        Some("duplicate_output_path")
    );
}

fn assert_xz_extracts(artifact: &Artifact) {
    let source = tempfile::tempdir().expect("create XZ source dir");
    let output = tempfile::tempdir().expect("create XZ output dir");
    let path = source.path().join("episode.ass.xz");
    let file = fs::File::create(&path).expect("create XZ fixture");
    let props = LzmaEncProps::new()
        .with_level(6)
        .with_dict_size(8 * 1024 * 1024);
    let mut encoder = XzWriter::new(file, &props).expect("configure XZ fixture encoder");
    encoder
        .write_all(b"[Script Info]\nTitle: XZ fixture\n")
        .expect("write XZ fixture");
    encoder.finish().expect("finish XZ fixture");

    let before = host_call_counts();
    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "episode.ass.xz",
        ArchivePluginFormat::Xz,
        None,
    );
    let after = host_call_counts();
    // Every xz stream header, block header, index and footer carries a CRC-32.
    assert!(
        after.crc > before.crc,
        "XZ extraction did not call the crypto crc32 import"
    );
    // The fixture's integrity check is xz's default CRC-64, which must reach
    // the catalog `crc` import rather than a guest implementation.
    assert!(
        after.crc64_xz > before.crc64_xz,
        "XZ extraction did not call the crypto crc import for CRC-64/XZ"
    );

    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "XZ extract failed: {:?}",
        response.message
    );
    assert_response_contains_file_bytes(
        &response,
        output.path(),
        b"[Script Info]\nTitle: XZ fixture\n",
        "XZ",
    );
}

// ---------------------------------------------------------------------------
// PAR2, through the real sandbox
// ---------------------------------------------------------------------------

/// The whole point of doing PAR2 in the guest: the source preopen is READ-ONLY,
/// so the repaired volume can only be materialized in the `TMPDIR` scratch, and
/// the extraction has to read it from there. A plugin that tried to repair in
/// place would fail here and nowhere else.
fn assert_par2_repairs_a_damaged_archive_before_extracting(artifact: &Artifact) {
    let source = tempfile::tempdir().expect("create PAR2 repair source dir");
    let output = tempfile::tempdir().expect("create PAR2 repair output dir");
    let contents = deterministic_bytes(0xC0DE_0001, 256 * 1024);
    let archive = source.path().join("payload.zip");
    create_zip_fixture_with_contents(&archive, "media/episode.bin", &contents);
    create_recovery_set(source.path(), std::slice::from_ref(&archive), 8);
    damage_slices(&archive, &[5, 11]);

    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "payload.zip",
        ArchivePluginFormat::Zip,
        None,
    );

    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "damaged-but-repairable archive did not extract: {:?}",
        response.message
    );
    assert_source_consumption(&response, source.path(), &["payload.zip"]);
    assert_eq!(
        fs::read(output.path().join("media/episode.bin")).expect("read repaired member"),
        contents,
        "PAR2 repair must reconstruct the original bytes"
    );
    assert!(
        fs::read(&archive).expect("read source archive") != contents,
        "the read-only source must not have been repaired in place"
    );
}

/// A recovery set over plain media: there is no archive to open, so the
/// repaired files are written straight into the writable output preopen for the
/// host's import pass.
fn assert_par2_emits_repaired_plain_files(artifact: &Artifact) {
    let source = tempfile::tempdir().expect("create PAR2 plain source dir");
    let output = tempfile::tempdir().expect("create PAR2 plain output dir");
    let contents = deterministic_bytes(0xC0DE_0002, 256 * 1024);
    let media = source.path().join("episode.mkv");
    fs::write(&media, &contents).expect("write plain fixture");
    create_recovery_set(source.path(), std::slice::from_ref(&media), 8);
    damage_slices(&media, &[7]);

    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "episode.mkv",
        ArchivePluginFormat::Rar,
        None,
    );

    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "plain-file recovery set did not emit: {:?}",
        response.message
    );
    assert_source_consumption(&response, source.path(), &["episode.mkv"]);
    assert_eq!(
        response
            .files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect::<Vec<_>>(),
        ["episode.mkv"]
    );
    assert_eq!(
        fs::read(output.path().join("episode.mkv")).expect("read emitted file"),
        contents
    );
}

fn assert_source_consumption(
    response: &ArchivePluginProcessResponse,
    source: &Path,
    replaced: &[&str],
) {
    assert_eq!(response.replaced_source_paths, replaced);
    let mut recovery = fs::read_dir(source)
        .expect("read recovery fixture")
        .map(|entry| entry.expect("fixture entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "par2")
        })
        .map(|path| path.file_name().unwrap().to_str().unwrap().to_string())
        .collect::<Vec<_>>();
    recovery.sort();
    assert!(!recovery.is_empty(), "fixture has recovery volumes");
    assert_eq!(response.processed_recovery_paths, recovery);
}

fn assert_par2_reports_misnamed_archive_sources(artifact: &Artifact) {
    let source = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    let contents = deterministic_bytes(0xC0DE_0005, 32 * 1024);
    let archive = source.path().join("payload.zip");
    create_zip_fixture_with_contents(&archive, "episode.bin", &contents);
    create_recovery_set(source.path(), std::slice::from_ref(&archive), 2);
    let actual = source.path().join("obfuscated.mkv");
    fs::rename(archive, &actual).unwrap();
    let original = fs::read(&actual).unwrap();
    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "obfuscated.mkv",
        ArchivePluginFormat::Zip,
        None,
    );
    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "{:?}",
        response.message
    );
    assert_source_consumption(&response, source.path(), &["obfuscated.mkv"]);
    assert_eq!(
        fs::read(output.path().join("episode.bin")).unwrap(),
        contents
    );
    assert_eq!(fs::read(actual).unwrap(), original);
}

#[cfg(unix)]
fn assert_par2_rejects_ambiguous_recovery_names(artifact: &Artifact) {
    let source = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    let actual = source.path().join(r"set\vol.par2");
    let nested = source.path().join("set/vol.par2");
    fs::write(&actual, b"ambiguous recovery input").unwrap();
    fs::create_dir_all(nested.parent().unwrap()).unwrap();
    fs::write(&nested, b"unrelated recovery file").unwrap();
    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "payload.zip",
        ArchivePluginFormat::Zip,
        None,
    );
    assert_eq!(response.status, ArchivePluginStatus::Failed);
    assert_eq!(
        response.error_code.as_deref(),
        Some("par2_unsafe_source_path")
    );
    assert!(response.replaced_source_paths.is_empty());
    assert!(response.processed_recovery_paths.is_empty());
    assert_eq!(fs::read(actual).unwrap(), b"ambiguous recovery input");
    assert_eq!(fs::read(nested).unwrap(), b"unrelated recovery file");
    assert_eq!(fs::read_dir(output.path()).unwrap().count(), 0);
}

#[cfg(unix)]
fn assert_par2_rejects_recovery_symlinks(artifact: &Artifact) {
    let source = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    let target = source.path().join("recovery.bin");
    fs::write(&target, b"original recovery input").unwrap();
    let link = source.path().join("recovery.par2");
    std::os::unix::fs::symlink("recovery.bin", &link).unwrap();
    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "payload.zip",
        ArchivePluginFormat::Zip,
        None,
    );
    assert_eq!(response.status, ArchivePluginStatus::Failed);
    assert_eq!(response.error_code.as_deref(), Some("par2_symlink_input"));
    assert!(response.replaced_source_paths.is_empty());
    assert!(response.processed_recovery_paths.is_empty());
    assert_eq!(fs::read(target).unwrap(), b"original recovery input");
    assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_dir(output.path()).unwrap().count(), 0);
}

fn assert_par2_reports_misnamed_plain_sources(artifact: &Artifact) {
    let source = tempfile::tempdir().expect("misnamed source");
    let output = tempfile::tempdir().expect("misnamed output");
    let contents = deterministic_bytes(0xC0DE_0004, 32 * 1024);
    let canonical = source.path().join("episode.mkv");
    fs::write(&canonical, &contents).expect("write protected media");
    create_recovery_set(source.path(), std::slice::from_ref(&canonical), 2);
    let actual = source.path().join("obfuscated.bin");
    fs::rename(&canonical, &actual).expect("misname fixture");
    let unrelated = source.path().join("unrelated.mkv");
    fs::write(&unrelated, b"unrelated media").expect("write unrelated sibling");

    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "obfuscated.bin",
        ArchivePluginFormat::Rar,
        None,
    );
    assert_eq!(
        response.status,
        ArchivePluginStatus::Ok,
        "{:?}",
        response.message
    );
    assert_source_consumption(&response, source.path(), &["obfuscated.bin"]);
    assert_eq!(
        fs::read(output.path().join("episode.mkv")).unwrap(),
        contents
    );
    assert_eq!(fs::read(&actual).unwrap(), contents, "source is preserved");
    assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated media");
}

fn assert_par2_unrepairable_damage_fails(artifact: &Artifact) {
    let source = tempfile::tempdir().expect("create PAR2 failure source dir");
    let output = tempfile::tempdir().expect("create PAR2 failure output dir");
    let contents = deterministic_bytes(0xC0DE_0003, 256 * 1024);
    let archive = source.path().join("payload.zip");
    create_zip_fixture_with_contents(&archive, "media/episode.bin", &contents);
    create_recovery_set(source.path(), std::slice::from_ref(&archive), 2);
    damage_slices(&archive, &[3, 6, 9, 12, 15, 18]);

    let response = extract_archive(
        artifact,
        source.path(),
        output.path(),
        "payload.zip",
        ArchivePluginFormat::Zip,
        None,
    );

    assert_eq!(response.status, ArchivePluginStatus::Failed);
    assert!(response.replaced_source_paths.is_empty());
    assert!(response.processed_recovery_paths.is_empty());
    assert_eq!(
        response.error_code.as_deref(),
        Some("par2_insufficient_recovery"),
        "{:?}",
        response.message
    );
    assert!(
        !output.path().join("media/episode.bin").exists(),
        "an unrepairable set must not leave partial output"
    );
}

fn assert_inspect_without_a_recovery_set_is_unsupported(artifact: &Artifact) {
    let source = stage_files(&[fixture_path("plain-rar4/rar4_store.rar")]);
    let output = tempfile::tempdir().expect("create inspect output dir");
    let response = call_archive_plugin(
        artifact,
        source.path(),
        output.path(),
        ArchivePluginOperation::Inspect {
            source_dir: GUEST_SOURCE_ROOT.to_string(),
            archive_path: None,
        },
    );
    assert_eq!(response.status, ArchivePluginStatus::UnsupportedFormat);
}

fn assert_request_path_escape_is_rejected(artifact: &Artifact) {
    let source = tempfile::tempdir().expect("create escape source dir");
    let output = tempfile::tempdir().expect("create escape output dir");
    let response = call_archive_plugin(
        artifact,
        source.path(),
        output.path(),
        ArchivePluginOperation::ExtractArchive {
            archive_path: format!("{GUEST_SOURCE_ROOT}/../outside.zip"),
            output_dir: GUEST_OUTPUT_ROOT.to_string(),
            format: ArchivePluginFormat::Zip,
            password: None,
        },
    );
    assert_eq!(response.status, ArchivePluginStatus::Failed);
}

// ---------------------------------------------------------------------------
// The host, reproduced
// ---------------------------------------------------------------------------

/// Store data for one invocation, mirroring `ArchiveComponentCtx`.
struct Ctx {
    table: ResourceTable,
    wasi: WasiCtx,
}

impl WasiView for Ctx {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl CryptoHost for Ctx {
    /// The host's AES core (AWS-LC), with the frozen validation order: key
    /// length, then block alignment, then IV length.
    fn aes_cbc_decrypt(
        &mut self,
        key: Vec<u8>,
        iv: Vec<u8>,
        data: Vec<u8>,
    ) -> Result<Vec<u8>, AesError> {
        AES_CALLS.fetch_add(1, Ordering::SeqCst);

        if key.len() != 16 && key.len() != 32 {
            return Err(AesError::BadKeyLength);
        }
        if !data.len().is_multiple_of(16) {
            return Err(AesError::BadBlockLength);
        }
        if iv.len() != 16 {
            return Err(AesError::BadIvLength);
        }

        let mut buffer = data;
        if !buffer.is_empty() {
            reference_cbc_decrypt(&key, &iv, &mut buffer);
        }
        Ok(buffer)
    }

    fn crc32(&mut self, seed: u32, data: Vec<u8>) -> u32 {
        CRC_CALLS.fetch_add(1, Ordering::SeqCst);
        let mut hasher = crc32fast::Hasher::new_with_initial(seed);
        hasher.update(&data);
        hasher.finalize()
    }

    /// The host's catalog CRC semantics (`crypto_host::crc`): `none` starts
    /// from the algorithm's initial value, `some(previous)` resumes from a
    /// finalized result. The plugin only asks for CRC-64/XZ; any other
    /// algorithm here is a plugin change the harness should learn about.
    fn crc(
        &mut self,
        algorithm: CrcAlgorithm,
        seed: Option<u64>,
        data: Vec<u8>,
    ) -> Result<u64, CrcError> {
        let CrcAlgorithm::Crc64Xz = algorithm else {
            panic!("unexpected crc algorithm from the plugin: {algorithm:?}");
        };
        CRC64_XZ_CALLS.fetch_add(1, Ordering::SeqCst);
        let algorithm = crc_fast::CrcAlgorithm::Crc64Xz;
        let mut digest = match seed {
            None => crc_fast::Digest::new(algorithm),
            Some(previous) => {
                let xorout = crc_fast::Digest::new_with_init_state(algorithm, 0).finalize();
                crc_fast::Digest::new_with_init_state(algorithm, previous ^ xorout)
            }
        };
        digest.update(&data);
        Ok(digest.finalize())
    }
}

/// An extractor has its archive and its output in directories, so the host has
/// nothing to hold for it.
impl held::Host for Ctx {
    fn length(&mut self, _payload: u32) -> Result<u64, held::PayloadError> {
        Err(held::PayloadError::NotAvailable)
    }

    fn read(
        &mut self,
        _payload: u32,
        _offset: u64,
        _length: u32,
    ) -> Result<Vec<u8>, held::PayloadError> {
        Err(held::PayloadError::NotAvailable)
    }

    fn create(&mut self) -> Result<u32, held::PayloadError> {
        Err(held::PayloadError::NotAvailable)
    }

    fn append(&mut self, _payload: u32, _bytes: Vec<u8>) -> Result<(), held::PayloadError> {
        Err(held::PayloadError::NotAvailable)
    }

    fn release(&mut self, _payload: u32) {}
}

impl held::HostWithStore<Ctx> for HasSelf<Ctx> {
    async fn http(
        _accessor: &Accessor<Ctx, Self>,
        _request: held::HttpRequest,
    ) -> Result<held::HttpResponse, held::HttpError> {
        Err(held::HttpError::Payload(held::PayloadError::NotAvailable))
    }
}

/// The runtime the store's futures run on. One for the whole test binary, since
/// WASI file handles stay tied to the runtime they were opened on.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("build the harness runtime")
    })
}

/// The payload import has an `async func`, so the engine has to accept the
/// component model's async types.
///
/// One engine for the whole file, so a component compiled for one check
/// serves every other.
fn engine() -> Engine {
    static ENGINE: std::sync::OnceLock<Engine> = std::sync::OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let mut config = Config::new();
            config
                .wasm_component_model(true)
                .wasm_component_model_async(true);
            Engine::new(&config).expect("create the component engine")
        })
        .clone()
}

/// Compile an artifact once. Every check instantiates the component, and
/// compiling is by far the slowest step. The lock is held while compiling so
/// tests running side by side share one compilation.
fn compiled(engine: &Engine, path: &Path) -> Component {
    static COMPILED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, Component>>,
    > = std::sync::OnceLock::new();
    let mut compiled = COMPILED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(component) = compiled.get(path) {
        return component.clone();
    }
    let component = Component::from_file(engine, path).expect("compile archive component");
    compiled.insert(path.to_path_buf(), component.clone());
    component
}

/// The WASI target a component is built for.
#[derive(Clone, Copy)]
enum WasiTarget {
    Wasip2,
    Wasip3,
}

impl WasiTarget {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Wasip2 => "wasm32-wasip2",
            Self::Wasip3 => "wasm32-wasip3",
        }
    }

    /// Register the WASI imports of a component built for this target. A
    /// Preview 3 component may import Preview 2 interfaces as well.
    fn add_to_linker(self, linker: &mut Linker<Ctx>) {
        wasmtime_wasi::p2::add_to_linker_async(linker).expect("register WASI Preview 2");
        match self {
            Self::Wasip2 => {}
            Self::Wasip3 => {
                wasmtime_wasi::p3::add_to_linker(linker).expect("register WASI Preview 3");
            }
        }
    }
}

/// A built component.
struct Artifact {
    path: PathBuf,
    target: WasiTarget,
}

/// Everything the world and the WASI of `target` import.
fn linker(engine: &Engine, target: WasiTarget) -> Linker<Ctx> {
    let mut linker = Linker::new(engine);
    target.add_to_linker(&mut linker);
    ArchiveExtractor::add_to_linker::<Ctx, HasSelf<Ctx>>(&mut linker, |ctx| ctx)
        .expect("register the archive host");
    linker
}

/// Instantiate the component under the host's sandbox: read-only source,
/// writable output, private `TMPDIR` scratch, captured stdio, no env beyond
/// `TMPDIR`, no network.
fn instance(artifact: &Artifact, source_dir: &Path, output_dir: &Path) -> (Store<Ctx>, Instance) {
    let engine = engine();
    let component = compiled(&engine, &artifact.path);
    let linker = linker(&engine, artifact.target);

    // Leaked deliberately: the scratch dir must outlive the store, and this
    // process is a single test binary.
    let scratch = Box::leak(Box::new(
        tempfile::tempdir().expect("create archive scratch dir"),
    ));
    let mut builder = WasiCtxBuilder::new();
    builder
        // The host captures guest stderr and tails it into its own error
        // messages; inheriting it here puts the same text in front of whoever
        // is reading the test failure.
        .inherit_stderr()
        .env("TMPDIR", GUEST_SCRATCH_ROOT)
        .preopened_dir(source_dir, GUEST_SOURCE_ROOT, FsPerms::ReadOnly)
        .expect("preopen archive source")
        .preopened_dir(output_dir, GUEST_OUTPUT_ROOT, FsPerms::ReadWrite)
        .expect("preopen archive output")
        .preopened_dir(scratch.path(), GUEST_SCRATCH_ROOT, FsPerms::ReadWrite)
        .expect("preopen archive scratch");

    let mut store = Store::new(
        &engine,
        Ctx {
            table: ResourceTable::new(),
            wasi: builder.build(),
        },
    );
    let instance = runtime()
        .block_on(linker.instantiate_async(&mut store, &component))
        .expect("instantiate archive component");
    (store, instance)
}

/// [`instance`] as a component of the world the plugin ships for.
fn instantiate(
    artifact: &Artifact,
    source_dir: &Path,
    output_dir: &Path,
) -> (Store<Ctx>, ArchiveExtractor) {
    let (mut store, instance) = instance(artifact, source_dir, output_dir);
    let plugin = ArchiveExtractor::new(&mut store, &instance).expect("find the world's exports");
    (store, plugin)
}

/// One request/response exchange, instance-per-request exactly as the host does.
fn call_archive_plugin(
    artifact: &Artifact,
    source_dir: &Path,
    output_dir: &Path,
    operation: ArchivePluginOperation,
) -> ArchivePluginProcessResponse {
    let (mut store, plugin) = instantiate(artifact, source_dir, output_dir);
    let request = serde_json::to_vec(&ArchivePluginProcessRequest { operation })
        .expect("serialize archive request");
    let bytes = runtime()
        .block_on(async {
            store
                .run_concurrent(async |accessor| plugin.call_process(accessor, request).await)
                .await?
        })
        .expect("archive component trapped")
        .unwrap_or_else(|error| panic!("archive component reported {error:?}"));
    serde_json::from_slice::<ArchivePluginProcessResponse>(&bytes).unwrap_or_else(|error| {
        panic!(
            "decode archive plugin response ({error}): {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

fn extract_archive(
    artifact: &Artifact,
    source: &Path,
    output: &Path,
    archive_name: &str,
    format: ArchivePluginFormat,
    password: Option<&str>,
) -> ArchivePluginProcessResponse {
    call_archive_plugin(
        artifact,
        source,
        output,
        ArchivePluginOperation::ExtractArchive {
            archive_path: format!("{GUEST_SOURCE_ROOT}/{archive_name}"),
            output_dir: GUEST_OUTPUT_ROOT.to_string(),
            format,
            password: password.map(str::to_string),
        },
    )
}

/// Build the RELEASE component. The conformance suite never tests a debug
/// artifact: the shipped plugin is what has to conform.
fn archive_plugin(target: WasiTarget) -> Artifact {
    let plugin_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .arg("build")
        .arg("--manifest-path")
        .arg(plugin_root.join("Cargo.toml"))
        .arg("--profile")
        .arg("plugin-release")
        .arg("--target")
        .arg(target.as_str())
        .status()
        .expect("run cargo build for archive plugin");
    assert!(status.success(), "archive plugin build failed: {status}");

    Artifact {
        path: plugin_root
            .join("target")
            .join(target.as_str())
            .join("plugin-release/archive_extraction_archive_extractor.wasm"),
        target,
    }
}

/// Build one of the PDK's example components.
fn example_component(example: &str, target: WasiTarget) -> Artifact {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../pdk/scryer-plugin-conformance/tests/fixtures/held_worlds");
    let built = fixture.join("target");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["build", "--locked", "--release", "--example", example])
        .args(["--target", target.as_str(), "--manifest-path"])
        .arg(fixture.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&built)
        .status()
        .expect("run cargo build for the example component");
    assert!(status.success(), "the example component does not build");
    Artifact {
        path: built
            .join(target.as_str())
            .join("release/examples")
            .join(format!("{example}.wasm")),
        target,
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn fixture_path(relative: &str) -> PathBuf {
    fixture_root().join(relative)
}

fn stage_files(files: &[PathBuf]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create archive source dir");
    for file in files {
        let name = file.file_name().expect("fixture has file name");
        fs::copy(file, dir.path().join(name))
            .unwrap_or_else(|error| panic!("copy {}: {error}", file.display()));
    }
    dir
}

fn par2_fixture_files() -> Vec<PathBuf> {
    let dir = fixture_path("par2");
    let mut files = fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect::<Vec<_>>();
    files.sort();
    files
}

/// Source slice size for generated recovery sets, matching the plugin's own
/// PAR2 unit tests so "damage slice N" means the same thing in both suites.
const PAR2_SLICE_BYTES: u64 = 4_096;

/// Deterministic xorshift64* bytes: reproducible and incompressible, so a ZIP
/// of them stays close to its own size and the slice map is dense.
fn deterministic_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed | 0x9E37_79B9_7F4A_7C15;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    out.truncate(len);
    out
}

/// Generate a real recovery set with par2-rs, with an explicit recovery-block
/// count so "repairable" and "unrepairable" are reproducible rather than a
/// function of the default percentage.
fn create_recovery_set(dir: &Path, inputs: &[PathBuf], recovery_blocks: u32) {
    let mut options = Par2CreatorOptions::with_output(
        dir.join("recovery"),
        Some(dir.to_path_buf()),
        inputs.to_vec(),
    );
    options.block_sizing = BlockSizing::Bytes(PAR2_SLICE_BYTES);
    options.recovery_amount = RecoveryAmount::Count(recovery_blocks);
    let creator = Par2Creator::new(options);
    let plan = creator.plan().expect("plan PAR2 creation");
    creator.create(&plan).expect("create PAR2 recovery set");
}

fn damage_slices(path: &Path, slices: &[u64]) {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open fixture for damage");
    for slice in slices {
        file.seek(SeekFrom::Start(slice * PAR2_SLICE_BYTES))
            .expect("seek to damaged slice");
        file.write_all(&vec![0xA5_u8; PAR2_SLICE_BYTES as usize])
            .expect("write damage");
    }
}

/// Cut `whole` into `parts` byte ranges named `{set_name}.001`, `.002`, …
fn split_file_into(whole: &Path, dir: &Path, set_name: &str, parts: usize) -> Vec<PathBuf> {
    let bytes = fs::read(whole).expect("read archive to split");
    bytes
        .chunks(bytes.len().div_ceil(parts))
        .enumerate()
        .map(|(index, chunk)| {
            let path = dir.join(format!("{set_name}.{:03}", index + 1));
            fs::write(&path, chunk).expect("write split part");
            path
        })
        .collect()
}

fn create_zip_fixture(path: &Path, entry_name: &str, payload: &[u8]) {
    create_zip_fixture_with_contents(path, entry_name, payload);
}

fn create_zip_fixture_with_contents(path: &Path, entry_name: &str, payload: &[u8]) {
    let file = fs::File::create(path).expect("create zip fixture");
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(entry_name, options)
        .expect("start zip file entry");
    zip.write_all(payload).expect("write zip payload");
    zip.finish().expect("finish zip fixture");
}

fn create_sevenz_fixture(path: &Path, entry_name: &str, payload: &[u8]) {
    create_sevenz_fixture_with_entries(path, &[(entry_name, payload)]);
}

fn create_sevenz_fixture_with_entries(path: &Path, entries: &[(&str, &[u8])]) {
    let temp = tempfile::tempdir().expect("create 7z fixture input dir");
    let mut archive = sevenz_turbo::ArchiveWriter::create(path).expect("create 7z fixture");
    for (index, (entry_name, payload)) in entries.iter().enumerate() {
        let source_path = temp.path().join(format!("payload-{index}.txt"));
        fs::write(&source_path, payload).expect("write 7z fixture payload");
        archive
            .push_archive_entry(
                sevenz_turbo::ArchiveEntry::from_path(&source_path, (*entry_name).to_string()),
                Some(fs::File::open(&source_path).expect("open 7z fixture payload")),
            )
            .expect("write 7z fixture entry");
    }
    archive.finish().expect("finish 7z fixture");
}

/// An AES-256 + LZMA2 7z with an encrypted header, as `7z a -p -mhe=on` makes.
fn create_encrypted_sevenz_fixture(path: &Path, entry_name: &str, payload: &[u8], password: &str) {
    create_encrypted_sevenz_fixture_with_header(path, entry_name, payload, password, true);
}

/// `encrypt_header: false` is `7z a -p -mhe=off`: the entry list stays readable.
fn create_encrypted_sevenz_fixture_with_header(
    path: &Path,
    entry_name: &str,
    payload: &[u8],
    password: &str,
    encrypt_header: bool,
) {
    use sevenz_turbo::encoder_options::{AesEncoderOptions, Lzma2Options};

    let mut archive = sevenz_turbo::ArchiveWriter::create(path).expect("create encrypted 7z");
    archive.set_content_methods(vec![
        AesEncoderOptions::new(sevenz_turbo::Password::new(password)).into(),
        Lzma2Options::default().into(),
    ]);
    archive.set_encrypt_header(encrypt_header);
    archive
        .push_archive_entry(
            sevenz_turbo::ArchiveEntry::new_file(entry_name),
            Some(payload),
        )
        .expect("write encrypted 7z entry");
    archive.finish().expect("finish encrypted 7z");
}

// ---------------------------------------------------------------------------
// Assertions
// ---------------------------------------------------------------------------

fn assert_response_contains_file_bytes(
    response: &ArchivePluginProcessResponse,
    output_dir: &Path,
    expected: &[u8],
    label: &str,
) {
    for file in &response.files {
        let path = output_dir.join(&file.relative_path);
        if fs::read(&path).is_ok_and(|actual| actual == expected) {
            return;
        }
    }
    panic!(
        "{label} response did not contain expected output bytes; files={:?}",
        response.files
    );
}

fn assert_response_files_are_byte_correct(
    response: &ArchivePluginProcessResponse,
    output_dir: &Path,
    label: &str,
) {
    assert!(
        !response.files.is_empty(),
        "{label} must return extracted files"
    );
    for file in &response.files {
        let path = output_dir.join(&file.relative_path);
        let bytes =
            fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        if let Some(size) = file.size {
            assert_eq!(
                bytes.len() as u64,
                size,
                "{label} size for {}",
                file.relative_path
            );
        }
        if let Some(checksum) = &file.checksum {
            let mut hasher = crc32fast::Hasher::new();
            hasher.update(&bytes);
            assert_eq!(
                format!("{:08x}", hasher.finalize()),
                *checksum,
                "{label} CRC for {}",
                file.relative_path
            );
        }
    }
}

#[derive(Clone, Copy)]
struct HostCallCounts {
    aes: usize,
    crc: usize,
    crc64_xz: usize,
}

fn host_call_counts() -> HostCallCounts {
    HostCallCounts {
        aes: AES_CALLS.load(Ordering::SeqCst),
        crc: CRC_CALLS.load(Ordering::SeqCst),
        crc64_xz: CRC64_XZ_CALLS.load(Ordering::SeqCst),
    }
}

/// The host's AES-CBC core, so a divergence means the plugin mangled the
/// buffers rather than that the reference is wrong.
fn reference_cbc_decrypt(key: &[u8], iv: &[u8], data: &mut [u8]) {
    let mut aes_key = MaybeUninit::<aws_lc_sys::AES_KEY>::uninit();
    let bits = (key.len() * 8) as u32;
    let set_key_result =
        unsafe { aws_lc_sys::AES_set_decrypt_key(key.as_ptr(), bits, aes_key.as_mut_ptr()) };
    assert_eq!(set_key_result, 0, "AWS-LC rejected AES key length");
    let aes_key = unsafe { aes_key.assume_init() };
    let mut iv = iv.to_vec();
    unsafe {
        aws_lc_sys::AES_cbc_encrypt(
            data.as_ptr(),
            data.as_mut_ptr(),
            data.len(),
            &aes_key,
            iv.as_mut_ptr(),
            aws_lc_sys::AES_DECRYPT,
        );
    }
}
