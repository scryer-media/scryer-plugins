//! A `mode: Generator` subtitle plugin that turns image subtitle streams into
//! text subtitles with Tesseract, and repairs OCR errors in text subtitles.
//!
//! * `generate` reads a staged image subtitle stream (Blu-ray PGS, or DVD
//!   VobSub with its `.idx` header) one display set at a time, recognises each
//!   shown subtitle with Tesseract 5 (LSTM engine) and Leptonica compiled into
//!   the component, cleans the text and answers SRT. The recognition model is
//!   a declared plugin resource the host fetches, verifies and stages; the
//!   plugin never falls back to another language's model.
//! * `cleanup` applies Subtitle Edit's OCR fix lists and this repository's
//!   overlay (`ocr-cleanup`) to an SRT file, changing only cue text.
//!
//! Both leave the text they answer with on the host, and cleanup reads its
//! subtitle from there when the request names one.
//!
//! Every other operation answers `unsupported`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image_subtitles::cues::CueAssembler;
use image_subtitles::{Bitmap, DecodeError, Event, Limits, StreamError, pgs, srt, vobsub};
use ocr_cleanup::Cleaner;
use scryer_plugin_pdk::held::{HeldError, HeldPayload};
use scryer_plugin_pdk::sdk::command::{PluginSubtitleCommand, PluginSubtitleCommandResult};
use scryer_plugin_sdk::{
    PluginDescriptor, PluginError, PluginErrorCode, PluginResource, PluginResult,
    ProviderDescriptor, SDK_VERSION, StagedPluginResource, SubtitleCapabilities,
    SubtitleDescriptor, SubtitleGeneratorInputKind, SubtitleImageCodec,
    SubtitlePluginCleanupRequest, SubtitlePluginCleanupResponse, SubtitlePluginGenerateRequest,
    SubtitlePluginGenerateResponse, SubtitleProviderMode, SubtitleQueryMediaKind,
    current_sdk_constraint,
};

mod cleanup;
mod tesseract;

use tesseract::Tesseract;

wit_bindgen::generate!({
    world: "scryer:subtitle/subtitle-provider@1.2.0",
    path: [
        "../../pdk/scryer-plugin-pdk/wit/host-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/runtime-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/payload-v1.0.0",
        "../../pdk/scryer-plugin-pdk/wit/subtitle-v1.2.0",
    ],
    generate_all,
});

scryer_plugin_pdk::scryer_subtitle_v1_2_component_main!(
    descriptor = descriptor,
    handler = handle_subtitle_command,
);

const PLUGIN_ID: &str = "ocr-tesseract";
const PLUGIN_NAME: &str = "OCR (Tesseract)";

/// A subtitle the stream never clears is shown for this long.
const DEFAULT_LAST_CUE_MS: u64 = 4_000;
/// Padding around a bitmap before recognition, in pixels.
const OCR_PADDING: usize = 16;
/// Most recognised pictures remembered for one stream. A picture shown again
/// (a repeated line, a sign) is read once; past this many the rest are read
/// each time.
const MAX_REMEMBERED_PICTURES: usize = 1_000_000;
/// Longest text kept from one recognised subtitle, in characters.
const MAX_CUE_CHARS: usize = 1_000;
/// Largest SRT the plugin writes or cleans.
const MAX_SRT_BYTES: usize = 32 * 1024 * 1024;
/// Most cues one cleanup request may hold.
const MAX_CLEANUP_CUES: usize = 200_000;

/// The error codes this plugin sends beside the well-known ones. Released
/// codes are API: never rename or reuse one.
pub mod codes {
    /// The requested language has no recognition model in this plugin.
    pub const OCR_LANGUAGE_UNSUPPORTED: &str = "ocr_language_unsupported";
    /// The request names no language to recognise.
    pub const OCR_LANGUAGE_MISSING: &str = "ocr_language_missing";
    /// The model for the language was not staged, or not at its declared size.
    pub const OCR_MODEL_MISSING: &str = "ocr_model_missing";
    /// Tesseract could not load the staged model.
    pub const OCR_MODEL_INVALID: &str = "ocr_model_invalid";
    /// The staged stream or its header could not be read or decoded.
    pub const OCR_INPUT_INVALID: &str = "ocr_input_invalid";
    /// The staged stream is over the size the plugin reads.
    pub const OCR_INPUT_TOO_LARGE: &str = "ocr_input_too_large";
    /// Recognition found no text in the stream.
    pub const OCR_NO_TEXT: &str = "ocr_no_text";
    /// The result is over the size the plugin writes.
    pub const OUTPUT_TOO_LARGE: &str = "output_too_large";
    /// Cleanup only reads SRT.
    pub const CLEANUP_FORMAT_UNSUPPORTED: &str = "cleanup_format_unsupported";
    /// Cleanup has no rules for the language.
    pub const CLEANUP_LANGUAGE_UNSUPPORTED: &str = "cleanup_language_unsupported";
    /// The subtitle to clean is too large, is not UTF-8 text (or base64 of
    /// it), or has too many cues.
    pub const CLEANUP_INPUT_INVALID: &str = "cleanup_input_invalid";

    pub const ALL: [&str; 11] = [
        OCR_LANGUAGE_UNSUPPORTED,
        OCR_LANGUAGE_MISSING,
        OCR_MODEL_MISSING,
        OCR_MODEL_INVALID,
        OCR_INPUT_INVALID,
        OCR_INPUT_TOO_LARGE,
        OCR_NO_TEXT,
        OUTPUT_TOO_LARGE,
        CLEANUP_FORMAT_UNSUPPORTED,
        CLEANUP_LANGUAGE_UNSUPPORTED,
        CLEANUP_INPUT_INVALID,
    ];
}

/// A recognition model the host fetches and stages for one language.
struct Model {
    /// Language code as subtitle search sends it.
    language: &'static str,
    /// The ISO 639-1 code for the same language, accepted in its place.
    short_code: &'static str,
    /// Tesseract's name for the model's language.
    tesseract_language: &'static core::ffi::CStr,
    resource_id: &'static str,
    url: &'static str,
    blake3: &'static str,
    size_bytes: u64,
}

/// The models this plugin declares. One entry per language.
const MODELS: &[Model] = &[Model {
    language: "eng",
    short_code: "en",
    tesseract_language: c"eng",
    resource_id: "tessdata-fast-eng",
    // tessdata_fast at 87416418657359cb625c412a48b6e1d6d41c29bd (Apache-2.0).
    url: "https://raw.githubusercontent.com/tesseract-ocr/tessdata_fast/87416418657359cb625c412a48b6e1d6d41c29bd/eng.traineddata",
    blake3: "325711fc74693b998a6d6cb2abe24ba8a3b317df69bf92fd58530939e2a49e6a",
    size_bytes: 4_113_088,
}];

async fn handle_subtitle_command(command: PluginSubtitleCommand) -> PluginSubtitleCommandResult {
    match command {
        PluginSubtitleCommand::Generate(request) => {
            PluginSubtitleCommandResult::Generate(into_result(generate(&request)))
        }
        PluginSubtitleCommand::Cleanup(request) => {
            PluginSubtitleCommandResult::Cleanup(into_result(cleanup_command(&request)))
        }
        PluginSubtitleCommand::ValidateConfig(_) => {
            PluginSubtitleCommandResult::ValidateConfig(PluginResult::Err(unsupported()))
        }
        PluginSubtitleCommand::Search(_) => {
            PluginSubtitleCommandResult::Search(PluginResult::Err(unsupported()))
        }
        PluginSubtitleCommand::Download(_) => {
            PluginSubtitleCommandResult::Download(PluginResult::Err(unsupported()))
        }
        PluginSubtitleCommand::Sync(_) => {
            PluginSubtitleCommandResult::Sync(PluginResult::Err(unsupported()))
        }
    }
}

fn into_result<T>(result: Result<T, PluginError>) -> PluginResult<T> {
    match result {
        Ok(value) => PluginResult::Ok(value),
        Err(error) => PluginResult::Err(error),
    }
}

fn unsupported() -> PluginError {
    scryer_plugin_pdk::plugin_error(
        PluginErrorCode::Unsupported,
        format!("{PLUGIN_NAME} generates subtitles from image subtitle streams and cleans text subtitles"),
    )
    .build()
}

fn error(code: &str, message: impl Into<String>) -> PluginError {
    scryer_plugin_pdk::plugin_error(PluginErrorCode::Other(code.to_string()), message).build()
}

/// Lower case, without a region or script subtag (`en-US` is `en`), and a
/// two-letter code mapped to the three-letter one of a language this plugin
/// has a model for. Any other code is passed on as it is, to be refused.
fn normalise_language(code: &str) -> String {
    let code = code.trim().to_ascii_lowercase();
    let primary = code.split(['-', '_']).next().unwrap_or_default();
    MODELS
        .iter()
        .find(|m| m.short_code == primary)
        .map_or_else(|| primary.to_string(), |m| m.language.to_string())
}

/// Tesseract writes typographic quotes where subtitle text uses straight
/// ones; straighten them before cleanup. Only recognised text goes through
/// this: cleanup of a downloaded subtitle keeps its quotes.
fn straighten_quotes(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201c}' | '\u{201d}' => '"',
            other => other,
        })
        .collect()
}

/// The language to recognise: the first requested one, else the track's.
fn requested_language(request: &SubtitlePluginGenerateRequest) -> Result<String, PluginError> {
    request
        .languages
        .iter()
        .map(|l| normalise_language(l))
        .find(|l| !l.is_empty())
        .or_else(|| {
            request
                .input
                .track
                .as_ref()
                .and_then(|t| t.language.as_deref())
                .map(normalise_language)
                .filter(|l| !l.is_empty())
        })
        .ok_or_else(|| {
            error(
                codes::OCR_LANGUAGE_MISSING,
                "the request names no language to recognise",
            )
        })
}

fn model_for(language: &str) -> Result<&'static Model, PluginError> {
    MODELS
        .iter()
        .find(|m| m.language == language)
        .ok_or_else(|| {
            error(
                codes::OCR_LANGUAGE_UNSUPPORTED,
                format!("{PLUGIN_NAME} has no recognition model for language {language}"),
            )
        })
}

/// Read the staged model, checking it is the declared resource at its
/// declared size.
fn read_model(model: &Model, resources: &[StagedPluginResource]) -> Result<Vec<u8>, PluginError> {
    let missing = |detail: &str| {
        error(
            codes::OCR_MODEL_MISSING,
            format!(
                "the {} recognition model ({}) was not staged: {detail}",
                model.language, model.resource_id
            ),
        )
    };
    let staged = resources
        .iter()
        .find(|r| r.id == model.resource_id)
        .ok_or_else(|| missing("not in the request"))?;
    if staged.size_bytes != model.size_bytes || !staged.blake3.eq_ignore_ascii_case(model.blake3) {
        return Err(missing("it is not the declared file"));
    }
    let file = File::open(&staged.path).map_err(|e| missing(&e.to_string()))?;
    let mut data = Vec::with_capacity(model.size_bytes as usize);
    file.take(model.size_bytes + 1)
        .read_to_end(&mut data)
        .map_err(|e| missing(&e.to_string()))?;
    if data.len() as u64 != model.size_bytes {
        return Err(missing("its size differs from the declared size"));
    }
    Ok(data)
}

fn decode_error(failure: DecodeError) -> PluginError {
    let code = match failure {
        DecodeError::InputTooLarge { .. } => codes::OCR_INPUT_TOO_LARGE,
        _ => codes::OCR_INPUT_INVALID,
    };
    error(code, failure.to_string())
}

/// Names a picture by its size and pixels, so the same picture is recognised
/// once per stream.
fn picture_key(bitmap: &Bitmap) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(bitmap.width as u64).to_le_bytes());
    hasher.update(&(bitmap.height as u64).to_le_bytes());
    hasher.update(&bitmap.pixels);
    *hasher.finalize().as_bytes()
}

fn generate(
    request: &SubtitlePluginGenerateRequest,
) -> Result<SubtitlePluginGenerateResponse, PluginError> {
    let input = &request.input;
    if input.kind != SubtitleGeneratorInputKind::ImageSubtitleStream {
        return Err(unsupported());
    }
    let codec = input.image_codec.ok_or_else(unsupported)?;
    let language = requested_language(request)?;
    let model = model_for(&language)?;
    let limits = Limits::default();
    if u64::try_from(input.size_bytes).unwrap_or(u64::MAX) > limits.max_input_bytes {
        return Err(error(
            codes::OCR_INPUT_TOO_LARGE,
            format!(
                "the subtitle stream is over {} bytes",
                limits.max_input_bytes
            ),
        ));
    }

    let engine = {
        let data = read_model(model, &request.resources)?;
        Tesseract::new(&data, model.tesseract_language)
            .map_err(|e| error(codes::OCR_MODEL_INVALID, e))?
    };
    let mut cues = CueAssembler::new(DEFAULT_LAST_CUE_MS, MAX_CUE_CHARS);
    let mut read: HashMap<[u8; 32], String> = HashMap::new();
    let mut sink = |event: Event| -> Result<(), String> {
        let key = picture_key(&event.bitmap);
        if let Some(text) = read.get(&key) {
            cues.push(event.start_ms, event.end_ms, text);
            return Ok(());
        }
        let text = engine.recognise(&event.bitmap.padded(OCR_PADDING))?;
        let text = ocr_cleanup::restore_music_notes(&straighten_quotes(&text));
        cues.push(event.start_ms, event.end_ms, &text);
        if read.len() < MAX_REMEMBERED_PICTURES {
            read.insert(key, text);
        }
        Ok(())
    };
    let stream = File::open(&input.path).map_err(|e| {
        error(
            codes::OCR_INPUT_INVALID,
            format!("open the staged stream: {e}"),
        )
    })?;
    let stream = BufReader::with_capacity(256 * 1024, stream);
    let decoded = match codec {
        SubtitleImageCodec::Pgs => pgs::decode(stream, &limits, &mut sink),
        SubtitleImageCodec::Vobsub => {
            let header = read_vobsub_header(input.codec_header_path.as_deref())?;
            vobsub::decode(stream, &header, &limits, &mut sink)
        }
        SubtitleImageCodec::DvbSubtitle => return Err(unsupported()),
    };
    match decoded {
        Ok(_) => {}
        Err(StreamError::Decode(e)) => return Err(decode_error(e)),
        Err(StreamError::Sink(message)) => return Err(error(codes::OCR_MODEL_INVALID, message)),
    }
    drop(engine);

    let mut cues = cues.finish();
    if cues.is_empty() {
        return Err(error(
            codes::OCR_NO_TEXT,
            "no text was recognised in the subtitle stream",
        ));
    }
    if let Some(cleaner) = Cleaner::for_language(&language) {
        cleaner.clean_cues(&mut cues);
    }
    let srt = srt::write(&cues);
    if srt.len() > MAX_SRT_BYTES {
        return Err(error(
            codes::OUTPUT_TOO_LARGE,
            "the recognised subtitle is too large",
        ));
    }
    Ok(SubtitlePluginGenerateResponse {
        content_base64: String::new(),
        held_content: Some(hold(&srt)?),
        format: "srt".to_string(),
    })
}

/// Leave the finished text on the host and answer its number for the reply.
fn hold(text: &str) -> Result<u32, PluginError> {
    HeldPayload::from_bytes(text.as_bytes())
        .map(HeldPayload::into_reply)
        .map_err(not_held)
}

fn not_held(failure: HeldError) -> PluginError {
    scryer_plugin_pdk::error::plugin_error_from(&failure.into())
}

fn read_vobsub_header(path: Option<&Path>) -> Result<vobsub::IdxHeader, PluginError> {
    let invalid =
        |detail: String| error(codes::OCR_INPUT_INVALID, format!("VobSub header: {detail}"));
    let path = path.ok_or_else(|| invalid("not staged".to_string()))?;
    let file = File::open(path).map_err(|e| invalid(e.to_string()))?;
    let mut text = String::new();
    file.take(vobsub::MAX_HEADER_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| invalid(e.to_string()))?;
    vobsub::IdxHeader::parse(&text).map_err(|e| invalid(e.to_string()))
}

fn cleanup_command(
    request: &SubtitlePluginCleanupRequest,
) -> Result<SubtitlePluginCleanupResponse, PluginError> {
    let cleaned = clean(request)?;
    Ok(SubtitlePluginCleanupResponse {
        content_base64: String::new(),
        held_content: Some(hold(&cleaned.text)?),
        format: "srt".to_string(),
        changes: cleaned.changes,
    })
}

fn clean(request: &SubtitlePluginCleanupRequest) -> Result<cleanup::Cleaned, PluginError> {
    if !request.format.trim().eq_ignore_ascii_case("srt") {
        return Err(error(
            codes::CLEANUP_FORMAT_UNSUPPORTED,
            format!("cleanup reads SRT, not {}", request.format),
        ));
    }
    let language = normalise_language(&request.language);
    let cleaner = Cleaner::for_language(&language).ok_or_else(|| {
        error(
            codes::CLEANUP_LANGUAGE_UNSUPPORTED,
            format!("cleanup has no rules for language {language}"),
        )
    })?;
    let text = String::from_utf8(cleanup_input(request)?)
        .map_err(|_| cleanup_invalid("the subtitle is not UTF-8 text"))?;
    let cleaned = cleanup::clean_srt(&text, &cleaner, MAX_CLEANUP_CUES)
        .map_err(|_| cleanup_invalid("the subtitle has too many cues"))?;
    if cleaned.text.len() > MAX_SRT_BYTES {
        return Err(error(
            codes::OUTPUT_TOO_LARGE,
            "the cleaned subtitle is too large",
        ));
    }
    Ok(cleaned)
}

fn cleanup_invalid(message: &str) -> PluginError {
    error(codes::CLEANUP_INPUT_INVALID, message)
}

/// The subtitle to clean: the one the host holds, or the one in the request.
fn cleanup_input(request: &SubtitlePluginCleanupRequest) -> Result<Vec<u8>, PluginError> {
    let too_large = || cleanup_invalid("the subtitle is too large");
    if let Some(number) = request.held_content {
        let held = HeldPayload::from_request(number).map_err(not_held)?;
        if held.len() > MAX_SRT_BYTES as u64 {
            return Err(too_large());
        }
        return held.read_all(MAX_SRT_BYTES).map_err(not_held);
    }
    if request.content_base64.len() > MAX_SRT_BYTES / 3 * 4 + 4 {
        return Err(too_large());
    }
    BASE64
        .decode(request.content_base64.trim())
        .map_err(|_| cleanup_invalid("the subtitle is not valid base64"))
}

fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        id: PLUGIN_ID.to_string(),
        name: PLUGIN_NAME.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        sdk_version: SDK_VERSION.to_string(),
        sdk_constraint: current_sdk_constraint(),
        socket_permissions: vec![],
        settings: vec![],
        provider: ProviderDescriptor::Subtitle(SubtitleDescriptor {
            provider_type: PLUGIN_ID.to_string(),
            provider_aliases: vec![],
            config_fields: vec![],
            default_base_url: None,
            allowed_hosts: vec![],
            capabilities: SubtitleCapabilities {
                mode: SubtitleProviderMode::Generator,
                supported_media_kinds: vec![
                    SubtitleQueryMediaKind::Movie,
                    SubtitleQueryMediaKind::Episode,
                ],
                recommended_facets: vec![],
                supports_hash_lookup: false,
                supports_forced: false,
                supports_hearing_impaired: false,
                supports_ai_translated: false,
                supports_machine_translated: false,
                supported_languages: MODELS.iter().map(|m| m.language.to_string()).collect(),
                sync: None,
                generator_inputs: vec![SubtitleGeneratorInputKind::ImageSubtitleStream],
                image_subtitle_codecs: vec![SubtitleImageCodec::Pgs, SubtitleImageCodec::Vobsub],
                generator_resources: MODELS
                    .iter()
                    .map(|m| PluginResource {
                        id: m.resource_id.to_string(),
                        url: m.url.to_string(),
                        blake3: m.blake3.to_string(),
                        size_bytes: m.size_bytes,
                        languages: vec![m.language.to_string()],
                    })
                    .collect(),
                supports_text_cleanup: true,
                text_cleanup_languages: ocr_cleanup::languages().map(str::to_string).collect(),
                ..SubtitleCapabilities::default()
            },
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_distinct_and_well_formed() {
        let mut seen = std::collections::HashSet::new();
        for code in codes::ALL {
            assert!(seen.insert(code), "{code}");
            assert!(
                code.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{code}"
            );
            assert!(
                PluginErrorCode::KNOWN.iter().all(|k| k.as_str() != code),
                "{code}"
            );
        }
    }

    #[test]
    fn declared_resources_validate_and_serve_their_language() {
        let PluginDescriptor {
            provider: ProviderDescriptor::Subtitle(subtitle),
            ..
        } = descriptor()
        else {
            panic!("subtitle descriptor");
        };
        let capabilities = subtitle.capabilities;
        assert!(
            scryer_plugin_sdk::validate_plugin_resources(&capabilities.generator_resources).is_ok()
        );
        for language in &capabilities.supported_languages {
            assert!(
                capabilities
                    .generator_resources
                    .iter()
                    .any(|r| r.serves_language(language))
            );
        }
        assert!(
            capabilities
                .text_cleanup_languages
                .iter()
                .any(|l| l == "eng")
        );
        assert!(capabilities.generates_from_image_codec(SubtitleImageCodec::Pgs));
        assert!(capabilities.generates_from_image_codec(SubtitleImageCodec::Vobsub));
        assert!(!capabilities.generates_from_image_codec(SubtitleImageCodec::DvbSubtitle));
    }

    #[test]
    fn a_missing_model_is_a_typed_error_not_a_fallback() {
        let model = model_for("eng").unwrap();
        let error = read_model(model, &[]).unwrap_err();
        assert_eq!(error.code.as_str(), codes::OCR_MODEL_MISSING);
        let wrong = StagedPluginResource {
            id: model.resource_id.to_string(),
            path: "/nonexistent".into(),
            size_bytes: model.size_bytes - 1,
            blake3: model.blake3.to_string(),
        };
        assert_eq!(
            read_model(model, &[wrong]).unwrap_err().code.as_str(),
            codes::OCR_MODEL_MISSING
        );
        assert_eq!(
            model_for("fra").err().unwrap().code.as_str(),
            codes::OCR_LANGUAGE_UNSUPPORTED
        );
    }

    #[test]
    fn a_staged_model_at_its_declared_size_is_read() {
        let model = Model {
            language: "tst",
            short_code: "ts",
            tesseract_language: c"tst",
            resource_id: "test-model",
            url: "https://example.invalid/model",
            blake3: "00",
            size_bytes: 5,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model");
        std::fs::write(&path, b"12345").unwrap();
        let staged = StagedPluginResource {
            id: "test-model".into(),
            path: path.clone(),
            size_bytes: 5,
            blake3: "00".into(),
        };
        assert_eq!(
            read_model(&model, std::slice::from_ref(&staged)).unwrap(),
            b"12345"
        );
        std::fs::write(&path, b"123456").unwrap();
        assert_eq!(
            read_model(&model, &[staged]).unwrap_err().code.as_str(),
            codes::OCR_MODEL_MISSING
        );
    }

    #[test]
    fn language_codes_normalise_to_the_model_language() {
        for code in ["eng", "ENG", " en ", "en-US", "en_GB", "eng-Latn"] {
            assert_eq!(normalise_language(code), "eng", "{code}");
        }
        assert_eq!(normalise_language("fr"), "fr");
        assert_eq!(normalise_language("jpn"), "jpn");
        assert_eq!(
            model_for(&normalise_language("fr"))
                .err()
                .unwrap()
                .code
                .as_str(),
            codes::OCR_LANGUAGE_UNSUPPORTED
        );
    }

    #[test]
    fn recognised_quotes_are_straightened() {
        assert_eq!(
            straighten_quotes("I\u{2019}m \u{201c}here\u{201d} \u{2018}cause"),
            "I'm \"here\" 'cause"
        );
    }

    fn cleanup_request(
        content: &str,
        format: &str,
        language: &str,
    ) -> SubtitlePluginCleanupRequest {
        SubtitlePluginCleanupRequest {
            content_base64: BASE64.encode(content),
            held_content: None,
            format: format.into(),
            language: language.into(),
            source: Default::default(),
        }
    }

    #[test]
    fn cleanup_repairs_srt_text_and_refuses_what_it_cannot_read() {
        let cleaned = clean(&cleanup_request(
            "1\n00:00:01,000 --> 00:00:02,000\n| know.\n",
            "SRT",
            "eng",
        ))
        .unwrap();
        assert_eq!(cleaned.changes, 1);
        assert_eq!(cleaned.text, "1\n00:00:01,000 --> 00:00:02,000\nI know.\n");
        let code = |r: Result<cleanup::Cleaned, PluginError>| {
            r.err().expect("a refusal").code.as_str().to_string()
        };
        assert_eq!(
            code(clean(&cleanup_request("", "ass", "eng"))),
            codes::CLEANUP_FORMAT_UNSUPPORTED
        );
        assert_eq!(
            code(clean(&cleanup_request("", "srt", "jpn"))),
            codes::CLEANUP_LANGUAGE_UNSUPPORTED
        );
        let mut bad = cleanup_request("", "srt", "eng");
        bad.content_base64 = "!!".into();
        assert_eq!(code(clean(&bad)), codes::CLEANUP_INPUT_INVALID);
        bad.content_base64 = BASE64.encode([0xff, 0xfe]);
        assert_eq!(code(clean(&bad)), codes::CLEANUP_INPUT_INVALID);
    }
}
