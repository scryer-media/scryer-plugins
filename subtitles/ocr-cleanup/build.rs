//! Turn the vendored Subtitle Edit OCR fix lists and the repository overlay
//! into static Rust tables, so the library never parses XML at run time.
//!
//! The upstream lists are read straight out of `vendor/subtitleedit/source.tar.zst`.
//!
//! Every regular expression is compiled here with the same engines and limits
//! the library uses: the `regex` crate when it can express the pattern, else
//! `fancy-regex` (lookaround) with a backtracking limit. A pattern neither
//! compiles, or one over the length limit, fails the build and names the rule.

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

#[path = "src/lists.rs"]
#[allow(dead_code)]
mod lists;

use lists::{GROUPS, Lists, dotnet_replacement, required_literal};

/// Scryer subtitle language codes (as subtitle search sends them) and the
/// upstream lists that serve each, in priority order.
const UPSTREAM_LANGUAGES: &[(&str, &[&str])] = &[
    ("dan", &["dan"]),
    ("deu", &["deu"]),
    ("ea", &["spa"]),
    ("eng", &["eng"]),
    ("fin", &["fin"]),
    ("fra", &["fra"]),
    ("hrv", &["hrv"]),
    ("hun", &["hun"]),
    ("ita", &["ita"]),
    ("mkd", &["mkd"]),
    ("nld", &["nld"]),
    ("nor", &["nor", "nob"]),
    ("pob", &["por"]),
    ("pol", &["pol"]),
    ("por", &["por"]),
    ("ron", &["ron"]),
    ("rus", &["rus"]),
    ("spa", &["spa"]),
    ("srp", &["srp"]),
    ("swe", &["swe"]),
];

/// Largest list file read.
const MAX_LIST_BYTES: u64 = 4 * 1024 * 1024;
/// Most entries read from the vendored archive.
const MAX_ARCHIVE_ENTRIES: usize = 256;

#[path = "src/engine.rs"]
#[allow(dead_code)]
mod engine;

/// The upstream lists in the vendored archive, by file name.
fn read_archive(path: &Path) -> BTreeMap<String, String> {
    println!("cargo:rerun-if-changed={}", path.display());
    let file = fs::File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let decoder =
        zstd::stream::Decoder::new(file).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut archive = tar::Archive::new(decoder);
    let mut lists = BTreeMap::new();
    for (count, entry) in archive.entries().expect("archive entries").enumerate() {
        assert!(
            count < MAX_ARCHIVE_ENTRIES,
            "{}: too many entries",
            path.display()
        );
        let entry = entry.expect("archive entry");
        let name = entry
            .path()
            .expect("entry path")
            .to_string_lossy()
            .into_owned();
        let Some(file_name) = name
            .rsplit('/')
            .next()
            .filter(|n| n.ends_with("_OCRFixReplaceList.xml"))
        else {
            continue;
        };
        let file_name = file_name.to_string();
        assert!(
            entry.size() <= MAX_LIST_BYTES,
            "{name} is over {MAX_LIST_BYTES} bytes"
        );
        let mut text = String::new();
        entry
            .take(MAX_LIST_BYTES + 1)
            .read_to_string(&mut text)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        lists.insert(file_name, text);
    }
    lists
}

fn read(path: &Path) -> String {
    println!("cargo:rerun-if-changed={}", path.display());
    let size = fs::metadata(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .len();
    assert!(
        size <= MAX_LIST_BYTES,
        "{} is over {MAX_LIST_BYTES} bytes",
        path.display()
    );
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn main() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let dictionaries = read_archive(&root.join("vendor/subtitleedit/source.tar.zst"));
    let overlays = root.join("overlay");
    println!("cargo:rerun-if-changed={}", overlays.display());
    println!("cargo:rerun-if-changed=src/lists.rs");

    let mut languages: BTreeMap<String, Lists> = BTreeMap::new();
    for (code, sources) in UPSTREAM_LANGUAGES {
        let mut merged: Option<Lists> = None;
        for source in *sources {
            let name = format!("{source}_OCRFixReplaceList.xml");
            let text = dictionaries
                .get(&name)
                .unwrap_or_else(|| panic!("{name} is not in the vendored archive"));
            let lists = Lists::parse_upstream(text).unwrap_or_else(|e| panic!("{name}: {e}"));
            match merged.as_mut() {
                Some(m) => m.merge_first_wins(lists),
                None => merged = Some(lists),
            }
        }
        languages.insert((*code).to_string(), merged.expect("one source"));
    }

    // Each overlay is named for a Scryer language code; one for a language
    // with no upstream list starts from an empty list.
    let mut overlay_files: Vec<PathBuf> = fs::read_dir(&overlays)
        .expect("overlay directory")
        .map(|e| e.expect("overlay entry").path())
        .filter(|p| p.extension().is_some_and(|e| e == "xml"))
        .collect();
    overlay_files.sort();
    for path in overlay_files {
        let code = path.file_stem().unwrap().to_str().unwrap().to_string();
        assert!(
            !code.is_empty() && code.chars().all(|c| c.is_ascii_lowercase()),
            "{}: overlay names are lowercase language codes",
            path.display()
        );
        let regexes = languages
            .entry(code)
            .or_default()
            .apply_overlay(&read(&path))
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        for find in regexes {
            if let Err(e) = engine::compile(&format!("(?m){find}")) {
                panic!(
                    "{}: overlay rule {find:?} does not compile: {e}",
                    path.display()
                );
            }
        }
    }

    let mut out = String::new();
    out.push_str("// Generated by build.rs from vendor/subtitleedit and overlay. Do not edit.\n\n");
    let mut index = String::new();
    for (code, lists) in &languages {
        let name = code.to_ascii_uppercase();
        let mut fields = String::new();
        for (g, group) in GROUPS.iter().enumerate() {
            let entries = &lists.groups[g];
            match *group {
                "RegularExpressions" => {
                    let mut kept = String::new();
                    for entry in entries {
                        let pattern = format!("(?m){}", entry.from);
                        let kind = match engine::compile(&pattern) {
                            Ok(engine::Compiled::Plain(_)) => "Plain",
                            Ok(engine::Compiled::Fancy(_)) => "Fancy",
                            Err(e) => panic!(
                                "{code}: RegularExpressions rule {:?} does not compile: {e}",
                                entry.from
                            ),
                        };
                        let replacement = dotnet_replacement(&entry.to);
                        let literal = required_literal(&entry.from);
                        writeln!(
                            kept,
                            "        RegexRule {{ pattern: {pattern:?}, engine: Engine::{kind}, replacement: {replacement:?}, literal: {literal:?} }},"
                        )
                        .unwrap();
                    }
                    writeln!(fields, "    regexes: &[\n{kept}    ],").unwrap();
                }
                "WholeWords" | "WholeLines" => {
                    // Looked up by key: sorted for binary search. Keys are
                    // unique, so order does not change the result.
                    let mut sorted: Vec<_> = entries.iter().collect();
                    sorted.sort_by(|a, b| a.from.cmp(&b.from));
                    let field = if *group == "WholeWords" {
                        "whole_words"
                    } else {
                        "whole_lines"
                    };
                    write_pairs(&mut fields, field, sorted.into_iter());
                }
                other => {
                    let field = match other {
                        "PartialWordsAlways" => "partial_words_always",
                        "PartialLinesAlways" => "partial_lines_always",
                        "PartialLines" => "partial_lines",
                        "BeginLines" => "begin_lines",
                        "EndLines" => "end_lines",
                        _ => unreachable!("{other}"),
                    };
                    write_pairs(&mut fields, field, entries.iter());
                }
            }
        }
        writeln!(out, "static {name}: RuleSet = RuleSet {{\n{fields}}};\n").unwrap();
        writeln!(index, "    ({code:?}, &{name}),").unwrap();
    }
    writeln!(
        out,
        "pub(crate) static RULE_SETS: &[(&str, &RuleSet)] = &[\n{index}];\n"
    )
    .unwrap();

    let dest = PathBuf::from(env::var("OUT_DIR").unwrap()).join("rules.rs");
    fs::write(dest, out).expect("write rules.rs");
}

fn write_pairs<'a>(out: &mut String, field: &str, entries: impl Iterator<Item = &'a lists::Entry>) {
    writeln!(out, "    {field}: &[").unwrap();
    for entry in entries {
        writeln!(out, "        ({:?}, {:?}),", entry.from, entry.to).unwrap();
    }
    writeln!(out, "    ],").unwrap();
}
