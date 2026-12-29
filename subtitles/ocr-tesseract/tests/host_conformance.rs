//! Conformance against the real Scryer subtitle host, run on the release
//! artifact.
//!
//! This plugin reads staged files, not host services: the image subtitle
//! stream and its codec header arrive as paths under WASI preopens. The suite
//! stages synthetic files the same way and drives the component through the
//! subtitle world. The English recognition model is part of the component.

use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use scryer_plugin_conformance::Script;
use scryer_plugin_conformance::held_store::HeldStore;
use scryer_plugin_conformance::subtitle::{
    Check, SubtitleConformance, call_subtitle, call_subtitle_with_held, instantiate,
    instantiate_with_wasi,
};
use scryer_plugin_sdk::command::{PluginSubtitleCommand, PluginSubtitleCommandResult};
use scryer_plugin_sdk::{
    PluginErrorCode, PluginResult, StagedPluginResource, SubtitleCleanupSource,
    SubtitleGeneratorInputKind, SubtitleGeneratorInputRef, SubtitleImageCodec,
    SubtitlePluginCleanupRequest, SubtitlePluginGenerateRequest, SubtitleQueryMediaKind,
};
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

const GUEST_INPUT_ROOT: &str = "/input";
const GUEST_RESOURCE_ROOT: &str = "/resources";
/// The resource releases before 0.3.0 declared for English. A host may still
/// have it cached.
const RETIRED_MODEL_ID: &str = "tessdata-fast-eng";

fn suite() -> SubtitleConformance {
    SubtitleConformance::new(env!("CARGO_MANIFEST_DIR"), "ocr-tesseract")
        .wasm("ocr_subtitle_plugin.wasm")
        .descriptor_id("ocr-tesseract")
        .mode("generator")
        .expects_descriptor(
            &["provider", "capabilities", "image_subtitle_codecs"],
            serde_json::json!(["pgs", "vobsub"]),
        )
        .expects_descriptor(
            &["provider", "capabilities", "supported_languages"],
            serde_json::json!(["eng"]),
        )
        .expects_descriptor(
            &["provider", "capabilities", "supports_text_cleanup"],
            serde_json::json!(true),
        )
        .without_services_import()
        // A generator validates no configuration and downloads nothing.
        .without(Check::ValidateConfig)
        .without(Check::Download)
        .without(Check::RefusedHostCapability)
    // `GenerateIsUnsupported` stays: the family probe asks for a media-file
    // generate, which this plugin does not offer.
}

#[test]
fn ocr_release_wasm_conforms_to_the_subtitle_host_contract() {
    let suite = suite();
    suite.run();
    assert_cleanup_round_trips(&suite);
    assert_cleanup_reads_a_held_input(&suite);
    assert_a_language_without_a_model_is_a_typed_refusal(&suite);
}

fn assert_cleanup_round_trips(suite: &SubtitleConformance) {
    let (mut store, plugin) = instantiate(&suite.wasm_path(), Script::default());
    let input = "1\r\n00:00:01,000 --> 00:00:02,000\r\n| know.\r\n";
    let result = call_subtitle(
        &mut store,
        &plugin,
        PluginSubtitleCommand::Cleanup(SubtitlePluginCleanupRequest {
            content_base64: BASE64.encode(input),
            held_content: None,
            format: "srt".to_string(),
            language: "eng".to_string(),
            source: SubtitleCleanupSource::Download,
        }),
    );
    let PluginSubtitleCommandResult::Cleanup(PluginResult::Ok(response)) = result else {
        panic!("cleanup must answer a cleanup result: {result:?}");
    };
    assert_eq!(response.changes, 1);
    assert_eq!(response.format, "srt");
    assert!(response.content_base64.is_empty());
    assert_eq!(
        held_text(&store.data().held, response.held_content),
        b"1\r\n00:00:01,000 --> 00:00:02,000\r\nI know.\r\n"
    );
    assert!(store.data().script.calls.is_empty());
}

fn assert_cleanup_reads_a_held_input(suite: &SubtitleConformance) {
    let (mut store, plugin) = instantiate(&suite.wasm_path(), Script::default());
    let input = b"1\r\n00:00:01,000 --> 00:00:02,000\r\n| know.\r\n".to_vec();
    let result = call_subtitle_with_held(&mut store, &plugin, input, |number| {
        PluginSubtitleCommand::Cleanup(SubtitlePluginCleanupRequest {
            content_base64: String::new(),
            held_content: Some(number),
            format: "srt".to_string(),
            language: "eng".to_string(),
            source: SubtitleCleanupSource::Download,
        })
    });
    let PluginSubtitleCommandResult::Cleanup(PluginResult::Ok(response)) = result else {
        panic!("cleanup must answer a cleanup result: {result:?}");
    };
    assert_eq!(response.changes, 1);
    assert!(response.content_base64.is_empty());
    assert_eq!(
        held_text(&store.data().held, response.held_content),
        b"1\r\n00:00:01,000 --> 00:00:02,000\r\nI know.\r\n"
    );
}

/// The text a reply left on the host.
fn held_text(held: &HeldStore, held_content: Option<u32>) -> Vec<u8> {
    let number = held_content.expect("the reply names its text on the host");
    held.content(number)
        .expect("the text the reply names is held")
        .to_vec()
}

fn image_request(
    input: &Path,
    size_bytes: u64,
    resources: Vec<StagedPluginResource>,
) -> SubtitlePluginGenerateRequest {
    SubtitlePluginGenerateRequest {
        media_kind: SubtitleQueryMediaKind::Movie,
        facet: None,
        input: SubtitleGeneratorInputRef {
            path: input.to_path_buf(),
            mime_type: "application/octet-stream".to_string(),
            duration_seconds: 10,
            size_bytes: size_bytes as i64,
            checksum: String::new(),
            kind: SubtitleGeneratorInputKind::ImageSubtitleStream,
            image_codec: Some(SubtitleImageCodec::Pgs),
            track: None,
            codec_header_path: None,
            codec_header_size_bytes: None,
        },
        languages: vec!["eng".to_string()],
        resources,
    }
}

fn staged_wasi(input_dir: &Path, resource_dir: Option<&Path>) -> wasmtime_wasi::WasiCtx {
    let mut builder = WasiCtxBuilder::new();
    builder.inherit_stderr();
    builder
        .preopened_dir(input_dir, GUEST_INPUT_ROOT, FsPerms::ReadOnly)
        .expect("preopen input");
    if let Some(resource_dir) = resource_dir {
        builder
            .preopened_dir(resource_dir, GUEST_RESOURCE_ROOT, FsPerms::ReadOnly)
            .expect("preopen resources");
    }
    builder.build()
}

fn assert_a_language_without_a_model_is_a_typed_refusal(suite: &SubtitleConformance) {
    let input_dir = tempfile::tempdir().unwrap();
    let sup = synthetic_pgs("HELLO WORLD");
    std::fs::write(input_dir.path().join("track.sup"), &sup).unwrap();

    let (mut store, plugin) = instantiate_with_wasi(
        &suite.wasm_path(),
        Script::default(),
        scryer_plugin_conformance::DefaultResponder,
        staged_wasi(input_dir.path(), None),
    );
    let mut request = image_request(
        &Path::new(GUEST_INPUT_ROOT).join("track.sup"),
        sup.len() as u64,
        Vec::new(),
    );
    request.languages = vec!["fra".to_string()];
    let result = call_subtitle(
        &mut store,
        &plugin,
        PluginSubtitleCommand::Generate(request),
    );
    let PluginSubtitleCommandResult::Generate(PluginResult::Err(error)) = result else {
        panic!("a language without a model must be refused in-band: {result:?}");
    };
    assert_eq!(
        error.code,
        PluginErrorCode::from("ocr_language_unsupported")
    );
}

/// Recognises the synthetic stream as English and checks the subtitle.
/// Answers the most linear memory the call grew to.
fn recognise_english(resource_dir: Option<&Path>, resources: Vec<StagedPluginResource>) -> usize {
    let input_dir = tempfile::tempdir().unwrap();
    let sup = synthetic_pgs("HELLO WORLD");
    std::fs::write(input_dir.path().join("track.sup"), &sup).unwrap();

    let (mut store, plugin) = instantiate_with_wasi(
        &suite().wasm_path(),
        Script::default(),
        scryer_plugin_conformance::DefaultResponder,
        staged_wasi(input_dir.path(), resource_dir),
    );
    store.limiter(|ctx| &mut ctx.memory);
    let request = image_request(
        &Path::new(GUEST_INPUT_ROOT).join("track.sup"),
        sup.len() as u64,
        resources,
    );
    let result = call_subtitle(
        &mut store,
        &plugin,
        PluginSubtitleCommand::Generate(request),
    );
    let PluginSubtitleCommandResult::Generate(PluginResult::Ok(response)) = result else {
        panic!("generate must succeed: {result:?}");
    };
    assert_eq!(response.format, "srt");
    assert!(response.content_base64.is_empty());
    let srt = String::from_utf8(held_text(&store.data().held, response.held_content)).unwrap();
    assert!(srt.contains("00:00:01,000 --> 00:00:03,000"), "{srt}");
    assert!(srt.to_uppercase().contains("HELLO WORLD"), "{srt}");
    assert!(store.data().script.calls.is_empty());
    store.data().memory.bytes
}

#[test]
fn recognises_english_with_nothing_staged() {
    recognise_english(None, Vec::new());
}

/// A host that still stages the model releases before 0.3.0 declared changes
/// nothing: the file here is not a model, and it is never read.
#[test]
fn a_staged_retired_model_is_ignored() {
    let resource_dir = tempfile::tempdir().unwrap();
    std::fs::write(resource_dir.path().join(RETIRED_MODEL_ID), b"not a model").unwrap();
    recognise_english(
        Some(resource_dir.path()),
        vec![StagedPluginResource {
            id: RETIRED_MODEL_ID.to_string(),
            path: Path::new(GUEST_RESOURCE_ROOT).join(RETIRED_MODEL_ID),
            size_bytes: 11,
            blake3: "00".to_string(),
        }],
    );
}

#[test]
#[ignore = "a measurement, not a gate"]
fn measure_the_linear_memory_of_an_english_call() {
    println!(
        "English recognition: {} bytes of linear memory",
        recognise_english(None, Vec::new())
    );
}

// ---------------------------------------------------------------------------
// A synthetic PGS stream: one subtitle shown from 1 s to 3 s, drawn with a
// 5x7 block font.
// ---------------------------------------------------------------------------

const SCALE: usize = 6;
const MARGIN: usize = 12;

fn glyph(c: char) -> [&'static str; 7] {
    match c {
        'H' => [
            "10001", "10001", "10001", "11111", "10001", "10001", "10001",
        ],
        'E' => [
            "11111", "10000", "10000", "11110", "10000", "10000", "11111",
        ],
        'L' => [
            "10000", "10000", "10000", "10000", "10000", "10000", "11111",
        ],
        'O' => [
            "01110", "10001", "10001", "10001", "10001", "10001", "01110",
        ],
        'W' => [
            "10001", "10001", "10001", "10101", "10101", "10101", "01010",
        ],
        'R' => [
            "11110", "10001", "10001", "11110", "10100", "10010", "10001",
        ],
        'D' => [
            "11110", "10001", "10001", "10001", "10001", "10001", "11110",
        ],
        _ => ["00000"; 7],
    }
}

/// Palette indexes: 0 transparent, 1 white text.
fn render(text: &str) -> (usize, usize, Vec<u8>) {
    let columns: usize = text.chars().map(|c| if c == ' ' { 3 } else { 6 }).sum();
    let width = columns * SCALE + 2 * MARGIN;
    let height = 7 * SCALE + 2 * MARGIN;
    let mut pixels = vec![0u8; width * height];
    let mut x0 = MARGIN;
    for c in text.chars() {
        if c == ' ' {
            x0 += 3 * SCALE;
            continue;
        }
        for (row, bits) in glyph(c).iter().enumerate() {
            for (col, bit) in bits.bytes().enumerate() {
                if bit != b'1' {
                    continue;
                }
                for dy in 0..SCALE {
                    let y = MARGIN + row * SCALE + dy;
                    let x = x0 + col * SCALE;
                    pixels[y * width + x..y * width + x + SCALE].fill(1);
                }
            }
        }
        x0 += 6 * SCALE;
    }
    (width, height, pixels)
}

fn rle(width: usize, pixels: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for line in pixels.chunks(width) {
        let mut i = 0;
        while i < line.len() {
            let colour = line[i];
            let mut run = 1;
            while i + run < line.len() && line[i + run] == colour && run < 16_383 {
                run += 1;
            }
            match (colour, run) {
                (0, n) if n < 64 => out.extend([0, n as u8]),
                (0, n) => out.extend([0, 0x40 | (n >> 8) as u8, n as u8]),
                (c, n) if n < 3 => out.extend(std::iter::repeat_n(c, n)),
                (c, n) if n < 64 => out.extend([0, 0x80 | n as u8, c]),
                (c, n) => out.extend([0, 0xC0 | (n >> 8) as u8, n as u8, c]),
            }
            i += run;
        }
        out.extend([0, 0]);
    }
    out
}

fn segment(out: &mut Vec<u8>, pts_ms: u32, kind: u8, payload: &[u8]) {
    out.extend(b"PG");
    out.extend((pts_ms * 90).to_be_bytes());
    out.extend(0u32.to_be_bytes());
    out.push(kind);
    out.extend((payload.len() as u16).to_be_bytes());
    out.extend(payload);
}

fn synthetic_pgs(text: &str) -> Vec<u8> {
    const VIDEO_W: u16 = 1920;
    const VIDEO_H: u16 = 1080;
    let (w, h, pixels) = render(text);
    let (x, y) = ((VIDEO_W as usize - w) / 2, VIDEO_H as usize - h - 60);
    let mut out = Vec::new();

    // Show at 1 s: composition, window, palette, object, end.
    let mut pcs = Vec::new();
    pcs.extend(VIDEO_W.to_be_bytes());
    pcs.extend(VIDEO_H.to_be_bytes());
    pcs.push(0x10);
    pcs.extend(0u16.to_be_bytes());
    pcs.extend([0x80, 0, 0, 1]);
    pcs.extend(0u16.to_be_bytes());
    pcs.extend([0, 0]);
    pcs.extend((x as u16).to_be_bytes());
    pcs.extend((y as u16).to_be_bytes());
    segment(&mut out, 1_000, 0x16, &pcs);

    let mut wds = vec![1, 0];
    for v in [x, y, w, h] {
        wds.extend((v as u16).to_be_bytes());
    }
    segment(&mut out, 1_000, 0x17, &wds);

    // Index 1: white (Y 235, Cr/Cb 128), opaque.
    segment(&mut out, 1_000, 0x14, &[0, 0, 1, 235, 128, 128, 255]);

    let data = rle(w, &pixels);
    let mut ods = Vec::new();
    ods.extend(0u16.to_be_bytes());
    ods.extend([0, 0xC0]);
    let length = (data.len() + 4) as u32;
    ods.extend(&length.to_be_bytes()[1..]);
    ods.extend((w as u16).to_be_bytes());
    ods.extend((h as u16).to_be_bytes());
    ods.extend(&data);
    segment(&mut out, 1_000, 0x15, &ods);
    segment(&mut out, 1_000, 0x80, &[]);

    // Clear at 3 s: a composition with no objects.
    let mut clear = Vec::new();
    clear.extend(VIDEO_W.to_be_bytes());
    clear.extend(VIDEO_H.to_be_bytes());
    clear.push(0x10);
    clear.extend(1u16.to_be_bytes());
    clear.extend([0x00, 0, 0, 0]);
    segment(&mut out, 3_000, 0x16, &clear);
    segment(&mut out, 3_000, 0x17, &wds);
    segment(&mut out, 3_000, 0x80, &[]);
    out
}
