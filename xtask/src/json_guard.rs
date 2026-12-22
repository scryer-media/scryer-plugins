//! Refuses JSON that a plugin reads or writes without the shared module.
//!
//! `pdk/scryer-plugin-json` bounds what it decodes and keeps a provider's
//! text out of its errors. A call straight to `serde_json` or `sonic-rs` does
//! neither, so plugin sources may hold only the ones listed in [`EXEMPTIONS`].
//! Tests are not read.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

/// The folders that hold plugins and the crates they share.
const PLUGIN_FOLDERS: &[&str] = &[
    "archive_extractors",
    "download_clients",
    "indexers",
    "lists",
    "notifications",
    "subtitles",
];

/// The `serde_json` items that decode or encode. Building a value, with
/// `json!` or by hand, is not one of them.
const SERDE_JSON_CODEC: &[&str] = &[
    "Deserializer",
    "Serializer",
    "StreamDeserializer",
    "from_reader",
    "from_slice",
    "from_str",
    "from_value",
    "to_string",
    "to_string_pretty",
    "to_value",
    "to_vec",
    "to_vec_pretty",
    "to_writer",
    "to_writer_pretty",
];

struct Exemption {
    /// A file, or a folder when it ends in `/`.
    path: &'static str,
    /// The functions that may call directly; a name ending in `*` is a
    /// prefix. Empty means the whole path.
    functions: &'static [&'static str],
    reason: &'static str,
}

const HOST_CALL: &str = "reads the host's request or writes its answer";
const STORED: &str = "reads or writes the plugin's own stored state or download reference";
const REQUEST_BODY: &str = "writes a request body";
const RESULT_VALUE: &str = "builds a value the host's result type holds as a tree";

const EXEMPTIONS: &[Exemption] = &[
    Exemption {
        path: "archive_extractors/archive-extraction/src/lib.rs",
        functions: &["describe", "process"],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/aria2/src/lib.rs",
        functions: &["parse_request", "respond", "scryer_*"],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/deluge/src/lib.rs",
        functions: &[
            "mark_imported_non_destructive",
            "respond",
            "scoped_feedback_scope",
            "scryer_*",
        ],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/downloadstation/src/lib.rs",
        functions: &["add_download", "control", "respond", "scryer_*"],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/flood/src/lib.rs",
        functions: &["parse_request", "respond", "scryer_*"],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/flood/src/lib.rs",
        functions: &["seed_config", "store_seed_config"],
        reason: STORED,
    },
    Exemption {
        path: "download_clients/freebox/src/lib.rs",
        functions: &["parse_request", "respond", "scryer_*"],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/qbittorrent/src/lib.rs",
        functions: &[
            "build_descriptor_json",
            "mark_imported_non_destructive",
            "plugin_error_response",
            "scoped_feedback_request",
            "scryer_*",
        ],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/rqbit/src/lib.rs",
        functions: &["scryer_*"],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/rqbit/src/lib.rs",
        functions: &["seed_config", "store_seed_config"],
        reason: STORED,
    },
    Exemption {
        path: "download_clients/rtorrent/src/lib.rs",
        functions: &["scoped_feedback_scope", "scryer_*"],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/rtorrent/src/lib.rs",
        functions: &["seed_config", "store_seed_config"],
        reason: STORED,
    },
    Exemption {
        path: "download_clients/torrent-blackhole/src/lib.rs",
        functions: &["control_download", "scryer_*"],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/transmission/src/lib.rs",
        functions: &[
            "parse_request",
            "respond",
            "scoped_feedback_scope",
            "scryer_*",
        ],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/tribler/src/lib.rs",
        functions: &["parse_request", "respond", "scryer_*"],
        reason: HOST_CALL,
    },
    Exemption {
        path: "download_clients/usenet-blackhole/src/lib.rs",
        functions: &["control_download", "scryer_*"],
        reason: HOST_CALL,
    },
    Exemption {
        path: "indexers/broadcasthe-net/src/lib.rs",
        functions: &["parse_response"],
        reason: RESULT_VALUE,
    },
    Exemption {
        path: "indexers/cardigann-engine/",
        functions: &[],
        reason: "runs definitions: baked definitions, compiled steps and sessions are its own data, and answers are walked in place",
    },
    Exemption {
        path: "indexers/eztv/src/lib.rs",
        functions: &["binding", "execute"],
        reason: STORED,
    },
    Exemption {
        path: "indexers/mediathekviewweb/src/api.rs",
        functions: &["parse_channels"],
        reason: "reads a list the operator typed into a setting",
    },
    Exemption {
        path: "indexers/newznab-common/",
        functions: &[],
        reason: "shares the Newznab and Torznab feed engine, which is converted on its own",
    },
    Exemption {
        path: "indexers/newznab/",
        functions: &[],
        reason: "shares the Newznab and Torznab feed engine, which is converted on its own",
    },
    Exemption {
        path: "indexers/rss-common/src/lib.rs",
        functions: &["build_result"],
        reason: RESULT_VALUE,
    },
    Exemption {
        path: "indexers/torrent-rss/src/lib.rs",
        functions: &["build_result"],
        reason: RESULT_VALUE,
    },
    Exemption {
        path: "indexers/torznab/src/lib.rs",
        functions: &["torznab_metadata_extractor"],
        reason: RESULT_VALUE,
    },
    Exemption {
        path: "indexers/tsukihime/src/lib.rs",
        functions: &["insert_json"],
        reason: RESULT_VALUE,
    },
    Exemption {
        path: "lists/simkl/src/custom_lists.rs",
        functions: &["custom_list"],
        reason: STORED,
    },
    Exemption {
        path: "notifications/notify-common/src/lib.rs",
        functions: &["send_json"],
        reason: "only archived plugins send through it",
    },
    Exemption {
        path: "subtitles/amenzb/src/lib.rs",
        functions: &[
            "candidate_for_link",
            "download",
            "load_hit_budget_state",
            "save_hit_budget_state",
        ],
        reason: STORED,
    },
    Exemption {
        path: "subtitles/animetosho-xyz/src/lib.rs",
        functions: &["candidate_for_link", "download"],
        reason: STORED,
    },
    Exemption {
        path: "subtitles/jimaku/src/lib.rs",
        functions: &["download", "search_entry_subtitles"],
        reason: STORED,
    },
    Exemption {
        path: "subtitles/subdl/src/lib.rs",
        functions: &["download", "provider_file_id"],
        reason: STORED,
    },
    Exemption {
        path: "subtitles/tsukihime/src/lib.rs",
        functions: &[
            "append_detail_candidates",
            "download",
            "load_rate_limit_state",
            "save_rate_limit_state",
        ],
        reason: STORED,
    },
    Exemption {
        path: "subtitles/wizdom/src/lib.rs",
        functions: &["download", "sub_to_candidate"],
        reason: STORED,
    },
    Exemption {
        path: "download_clients/deluge/src/lib.rs",
        functions: &["raw_call"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "download_clients/downloadstation/src/lib.rs",
        functions: &["file_station_info"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "download_clients/flood/src/lib.rs",
        functions: &["api_call", "authenticate"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "download_clients/freebox/src/lib.rs",
        functions: &["send"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "download_clients/transmission/src/lib.rs",
        functions: &["rpc_answer"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "download_clients/tribler/src/lib.rs",
        functions: &[
            "add_uri",
            "control",
            "request_ignoring_missing",
            "request_json",
        ],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "indexers/broadcasthe-net/src/lib.rs",
        functions: &["execute_query"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "indexers/mediathekviewweb/src/api.rs",
        functions: &["body"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "lists/anilist/src/lib.rs",
        functions: &["graphql_request"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/apprise/src/lib.rs",
        functions: &["send_notification"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/discord/src/lib.rs",
        functions: &["send_notification"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/emby/src/lib.rs",
        functions: &["build_media_updated_request"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/gotify/src/lib.rs",
        functions: &["send_notification"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/jellyfin/src/lib.rs",
        functions: &["build_http_request"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/kodi/src/lib.rs",
        functions: &["json_rpc"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/notifiarr/src/lib.rs",
        functions: &["send_notification"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/ntfy/src/lib.rs",
        functions: &["send_notification"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/pushbullet/src/lib.rs",
        functions: &["json"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/pushcut/src/lib.rs",
        functions: &["send_notification"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/signal/src/lib.rs",
        functions: &["send_notification"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/slack/src/lib.rs",
        functions: &["send_notification"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/telegram/src/lib.rs",
        functions: &["send_notification"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "notifications/webhook/src/lib.rs",
        functions: &["send_notification"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "subtitles/legendasnet/src/lib.rs",
        functions: &["token"],
        reason: REQUEST_BODY,
    },
    Exemption {
        path: "subtitles/opensubtitles/src/lib.rs",
        functions: &["download_subtitle_file", "ensure_authenticated"],
        reason: REQUEST_BODY,
    },
];

/// One direct call.
#[derive(Debug)]
struct DirectCall {
    line: usize,
    function: String,
    call: String,
}

pub(crate) fn direct_json_violations(repo_root: &Path) -> Result<Vec<String>> {
    violations(repo_root, EXEMPTIONS)
}

fn violations(repo_root: &Path, exemptions: &[Exemption]) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let mut used = BTreeSet::new();
    for folder in PLUGIN_FOLDERS {
        let folder = repo_root.join(folder);
        if !folder.is_dir() {
            continue;
        }
        for plugin in sorted_entries(&folder)? {
            let source = plugin.join("src");
            if source.is_dir() {
                scan_crate(repo_root, &source, exemptions, &mut used, &mut found)?;
            }
        }
    }
    for (index, exemption) in exemptions.iter().enumerate() {
        let names: &[&str] = if exemption.functions.is_empty() {
            &[""]
        } else {
            exemption.functions
        };
        for name in names {
            if !used.contains(&(index, *name)) {
                found.push(format!(
                    "the direct JSON exemption for {} {name} ({}) matches no call; remove it",
                    exemption.path, exemption.reason
                ));
            }
        }
    }
    Ok(found)
}

fn scan_crate(
    repo_root: &Path,
    source: &Path,
    exemptions: &[Exemption],
    used: &mut BTreeSet<(usize, &'static str)>,
    found: &mut Vec<String>,
) -> Result<()> {
    let mut files = Vec::new();
    rust_files(source, &mut files)?;
    let mut parsed = Vec::with_capacity(files.len());
    let mut test_modules = Vec::new();
    for path in files {
        let text = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let tokens = tokens(&text);
        let mut scan = Scan::new(&path, &tokens);
        scan.run();
        test_modules.append(&mut scan.test_modules);
        parsed.push((path, scan.calls));
    }
    for (path, calls) in parsed {
        if test_modules
            .iter()
            .any(|module| path == module.with_extension("rs") || path.starts_with(module))
        {
            continue;
        }
        let relative = path
            .strip_prefix(repo_root)
            .with_context(|| format!("{} is outside the repository", path.display()))?
            .to_string_lossy()
            .replace('\\', "/");
        for call in calls {
            let mut allowed = false;
            for (index, exemption) in exemptions.iter().enumerate() {
                if let Some(name) = exemption.covers(&relative, &call.function) {
                    used.insert((index, name));
                    allowed = true;
                }
            }
            if !allowed {
                found.push(format!(
                    "{relative}:{} `{}` calls {} directly; use scryer_plugin_json",
                    call.line, call.function, call.call
                ));
            }
        }
    }
    Ok(())
}

impl Exemption {
    /// The entry of `functions` that covers this call, or an empty name when
    /// the whole path is exempt.
    fn covers(&self, path: &str, function: &str) -> Option<&'static str> {
        let in_path = if self.path.ends_with('/') {
            path.starts_with(self.path)
        } else {
            path == self.path
        };
        if !in_path {
            return None;
        }
        if self.functions.is_empty() {
            return Some("");
        }
        self.functions
            .iter()
            .copied()
            .find(|name| match name.strip_suffix('*') {
                Some(prefix) => function.starts_with(prefix),
                None => function == *name,
            })
    }
}

fn sorted_entries(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(folder)
        .with_context(|| format!("failed to read {}", folder.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("failed to read {}", folder.display()))?;
    entries.sort();
    Ok(entries)
}

fn rust_files(folder: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for path in sorted_entries(folder)? {
        if path.is_dir() {
            rust_files(&path, files)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Token<'a> {
    Name(&'a str),
    Text(&'a str),
    Mark(char),
}

/// A source file as names, string literals and punctuation, each with its
/// line. Comments, lifetimes, characters and numbers are left out: none can
/// hold a call.
fn tokens(source: &str) -> Vec<(usize, Token<'_>)> {
    let bytes = source.as_bytes();
    let at = |index: usize| bytes.get(index).copied().unwrap_or(0);
    let is_name = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80;
    let mut found = Vec::new();
    let mut line = 1;
    let mut index = 0;
    while index < bytes.len() {
        let start = index;
        let mut token = None;
        match at(index) {
            b'/' if at(index + 1) == b'/' => {
                while index < bytes.len() && at(index) != b'\n' {
                    index += 1;
                }
            }
            b'/' if at(index + 1) == b'*' => {
                let mut depth = 0;
                while index < bytes.len() {
                    match (at(index), at(index + 1)) {
                        (b'/', b'*') => (depth, index) = (depth + 1, index + 2),
                        (b'*', b'/') => (depth, index) = (depth - 1, index + 2),
                        _ => index += 1,
                    }
                    if depth == 0 {
                        break;
                    }
                }
            }
            b'"' => {
                index = quoted_end(bytes, index);
                token = Some(Token::Text(
                    source.get(start + 1..index - 1).unwrap_or_default(),
                ));
            }
            b'\'' => {
                if at(index + 1) == b'\\' {
                    index += 3;
                    while index < bytes.len() && at(index) != b'\'' {
                        index += 1;
                    }
                    index += 1;
                } else {
                    let width = source[index + 1..].chars().next().map_or(1, char::len_utf8);
                    // Without a closing quote it is a lifetime.
                    index += 1;
                    if at(index + width) == b'\'' {
                        index += width + 1;
                    }
                }
            }
            byte if byte.is_ascii_digit() => {
                while is_name(at(index)) {
                    index += 1;
                }
            }
            byte if is_name(byte) => {
                while is_name(at(index)) {
                    index += 1;
                }
                let name = &source[start..index];
                let mut hashes = 0;
                while at(index + hashes) == b'#' {
                    hashes += 1;
                }
                let raw = matches!(name, "r" | "br" | "cr");
                if raw && at(index + hashes) == b'"' {
                    let close = format!("\"{}", "#".repeat(hashes));
                    let body = index + hashes + 1;
                    let length = source[body..].find(&close);
                    index = length.map_or(bytes.len(), |length| body + length + close.len());
                    token = Some(Token::Text(
                        length
                            .and_then(|length| source.get(body..body + length))
                            .unwrap_or_default(),
                    ));
                } else if name == "r" && hashes == 1 {
                    // `r#name`: the name follows as its own token.
                    index += 1;
                } else {
                    token = Some(Token::Name(name));
                }
            }
            byte => {
                index += 1;
                if !byte.is_ascii_whitespace() {
                    token = Some(Token::Mark(char::from(byte)));
                }
            }
        }
        if let Some(token) = token {
            found.push((line, token));
        }
        index = index.min(bytes.len());
        line += bytes[start..index]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count();
    }
    found
}

/// The position after a string literal that opens at `index`.
fn quoted_end(bytes: &[u8], mut index: usize) -> usize {
    index += 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}

struct Scan<'a> {
    tokens: &'a [(usize, Token<'a>)],
    /// Where this file's child modules live.
    children: PathBuf,
    /// The file's own folder, which a `#[path]` is relative to.
    folder: PathBuf,
    calls: Vec<DirectCall>,
    /// Test-only modules in files of their own, without the extension.
    test_modules: Vec<PathBuf>,
}

impl<'a> Scan<'a> {
    fn new(path: &Path, tokens: &'a [(usize, Token<'a>)]) -> Self {
        let folder = path.parent().unwrap_or(Path::new("")).to_path_buf();
        let stem = path.file_stem().unwrap_or_default();
        let children = if stem == "lib" || stem == "main" || stem == "mod" {
            folder.clone()
        } else {
            folder.join(stem)
        };
        Self {
            tokens,
            children,
            folder,
            calls: Vec::new(),
            test_modules: Vec::new(),
        }
    }

    fn name(&self, index: usize) -> Option<&'a str> {
        match self.tokens.get(index) {
            Some((_, Token::Name(name))) => Some(name),
            _ => None,
        }
    }

    fn mark(&self, index: usize, mark: char) -> bool {
        matches!(self.tokens.get(index), Some((_, Token::Mark(found))) if *found == mark)
    }

    fn separator(&self, index: usize) -> bool {
        self.mark(index, ':') && self.mark(index + 1, ':')
    }

    /// The position after the bracket that closes the one at `index`.
    fn close(&self, index: usize) -> usize {
        let mut depth = 0;
        for (offset, (_, token)) in self.tokens.iter().enumerate().skip(index) {
            match token {
                Token::Mark('(' | '[' | '{') => depth += 1,
                Token::Mark(')' | ']' | '}') => depth -= 1,
                Token::Mark(_) | Token::Name(_) | Token::Text(_) => {}
            }
            if depth == 0 {
                return offset + 1;
            }
        }
        self.tokens.len()
    }

    fn run(&mut self) {
        // The function each open brace belongs to, when it is a body.
        let mut scopes: Vec<Option<&'a str>> = Vec::new();
        let mut signature = None;
        let mut index = 0;
        while index < self.tokens.len() {
            if self.mark(index, '#') {
                let (after, test_only, path) = self.attributes(index);
                index = if test_only {
                    self.skip_item(after, path)
                } else {
                    after
                };
                continue;
            }
            match &self.tokens[index].1 {
                Token::Mark('{') => scopes.push(signature.take()),
                Token::Mark('}') => {
                    scopes.pop();
                }
                Token::Mark(';') => signature = None,
                Token::Name("fn") => signature = self.name(index + 1).or(signature),
                Token::Name(_) => {
                    let function = scopes.iter().rev().find_map(|scope| *scope);
                    self.check(index, function.unwrap_or("(no function)"));
                }
                Token::Mark(_) | Token::Text(_) => {}
            }
            index += 1;
        }
    }

    fn check(&mut self, index: usize, function: &str) {
        let mut calls = Vec::new();
        match self.name(index) {
            Some(krate @ ("serde_json" | "sonic_rs")) => {
                if self.name(index + 1) == Some("as") {
                    // Under another name the calls could not be seen.
                    calls.push((index, format!("{krate} under another name")));
                } else if self.separator(index + 1) {
                    self.check_path(index + 3, krate, krate == "sonic_rs", &mut calls);
                }
            }
            // `HttpResponse::json` decodes with `serde_json`.
            Some("json") if index > 0 && self.mark(index - 1, '.') => {
                let no_arguments = self.mark(index + 1, '(') && self.mark(index + 2, ')');
                if no_arguments || self.separator(index + 1) {
                    calls.push((index, "HttpResponse::json".to_string()));
                }
            }
            // Printing a value encodes it.
            Some("json") if self.mark(index + 1, '!') => {
                let after = self.close(index + 2);
                if self.mark(after, '.') && self.name(after + 1) == Some("to_string") {
                    calls.push((after + 1, "json!(..).to_string".to_string()));
                }
            }
            _ => {}
        }
        self.calls
            .extend(calls.into_iter().map(|(index, call)| DirectCall {
                line: self.tokens[index].0,
                function: function.to_string(),
                call,
            }));
    }

    /// The direct calls a path names, or a group of paths in a `use`.
    fn check_path(
        &self,
        index: usize,
        before: &str,
        every_item: bool,
        calls: &mut Vec<(usize, String)>,
    ) {
        if self.mark(index, '*') {
            calls.push((index, format!("{before}::*")));
        } else if self.mark(index, '{') {
            let end = self.close(index) - 1;
            let mut item = index + 1;
            while item < end {
                self.check_path(item, before, every_item, calls);
                while item < end && !self.mark(item, ',') {
                    item = if self.mark(item, '{') {
                        self.close(item)
                    } else {
                        item + 1
                    };
                }
                item += 1;
            }
        } else if let Some(name) = self.name(index) {
            let path = format!("{before}::{name}");
            if every_item || SERDE_JSON_CODEC.contains(&name) {
                calls.push((index, path));
            } else if self.separator(index + 1) {
                self.check_path(index + 3, &path, every_item, calls);
            }
        }
    }

    /// Reads the attributes at `index`: the position after them, whether they
    /// limit their item to tests, and the value of a `#[path]`.
    fn attributes(&self, mut index: usize) -> (usize, bool, Option<&'a str>) {
        let mut test_only = false;
        let mut path = None;
        while self.mark(index, '#') {
            let open = index + 1 + usize::from(self.mark(index + 1, '!'));
            if !self.mark(open, '[') {
                return (index + 1, test_only, path);
            }
            let end = self.close(open);
            match self.name(open + 1) {
                Some("test") => test_only |= self.mark(open + 2, ']'),
                Some("cfg") => test_only |= self.requires_test(open + 3),
                Some("path") => {
                    if let Some((_, Token::Text(text))) = self.tokens.get(open + 3) {
                        path = Some(*text);
                    }
                }
                _ => {}
            }
            index = end;
        }
        (index, test_only, path)
    }

    /// Whether the `cfg` condition at `index` holds in tests only.
    fn requires_test(&self, index: usize) -> bool {
        match self.name(index) {
            Some("test") => true,
            Some("all") => {
                let end = self.close(index + 1) - 1;
                let mut item = index + 2;
                while item < end {
                    if self.requires_test(item) {
                        return true;
                    }
                    while item < end && !self.mark(item, ',') {
                        item = if self.mark(item, '(') {
                            self.close(item)
                        } else {
                            item + 1
                        };
                    }
                    item += 1;
                }
                false
            }
            _ => false,
        }
    }

    /// The position after a test-only item, field or statement.
    fn skip_item(&mut self, start: usize, path: Option<&str>) -> usize {
        let mut index = start;
        if self.name(index) == Some("pub") {
            index += 1;
            if self.mark(index, '(') {
                index = self.close(index);
            }
        }
        let keyword = self.name(index);
        if keyword == Some("mod")
            && self.mark(index + 2, ';')
            && let Some(name) = self.name(index + 1)
        {
            self.test_modules.push(match path {
                Some(path) => self.folder.join(path).with_extension(""),
                None => self.children.join(name),
            });
        }
        let is_item = matches!(
            keyword,
            Some(
                "async"
                    | "const"
                    | "enum"
                    | "extern"
                    | "fn"
                    | "impl"
                    | "mod"
                    | "static"
                    | "struct"
                    | "trait"
                    | "type"
                    | "unsafe"
                    | "use"
            )
        );
        while index < self.tokens.len() {
            match &self.tokens[index].1 {
                Token::Mark('{') => return self.close(index),
                Token::Mark('(' | '[') => index = self.close(index),
                Token::Mark(';') => return index + 1,
                Token::Mark(',') if !is_item => return index + 1,
                Token::Mark(')' | ']' | '}') => return index,
                Token::Mark(_) | Token::Name(_) | Token::Text(_) => index += 1,
            }
        }
        index
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_EXEMPTIONS: &[Exemption] = &[
        Exemption {
            path: "indexers/fixture/src/lib.rs",
            functions: &["scryer_*", "stored"],
            reason: "fixture",
        },
        Exemption {
            path: "indexers/other/",
            functions: &[],
            reason: "fixture",
        },
    ];

    fn check(files: &[(&str, &str)], exemptions: &'static [Exemption]) -> Vec<String> {
        let repo = tempfile::tempdir().expect("temp repo");
        for (path, text) in files {
            let path = repo.path().join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("folder");
            fs::write(path, text).expect("source");
        }
        violations(repo.path(), exemptions).expect("the guard runs")
    }

    #[test]
    fn direct_calls_are_named_by_line_and_function() {
        let source = r#"
use serde_json::{Value, from_slice};
fn read(body: &[u8]) -> Value {
    serde_json::from_slice::<Value>(body).unwrap()
}
struct Client;
impl Client {
    fn write(&self) -> String {
        let body = serde_json::json!({ "a": serde_json::to_value(1).unwrap() });
        let _ = response.json::<Value>();
        let _ = Some(1).map(serde_json::to_vec);
        serde_json::json!({ "a": 1 }).to_string()
    }
}
fn lazy(text: &str) { sonic_rs::to_array_iter(text); }
fn fine() -> Value { scryer_plugin_json::from_str("1").unwrap_or(serde_json::json!(1)) }
"#;
        assert_eq!(
            check(&[("indexers/fixture/src/lib.rs", source)], &[]),
            [
                "indexers/fixture/src/lib.rs:2 `(no function)` calls serde_json::from_slice directly; use scryer_plugin_json",
                "indexers/fixture/src/lib.rs:4 `read` calls serde_json::from_slice directly; use scryer_plugin_json",
                "indexers/fixture/src/lib.rs:9 `write` calls serde_json::to_value directly; use scryer_plugin_json",
                "indexers/fixture/src/lib.rs:10 `write` calls HttpResponse::json directly; use scryer_plugin_json",
                "indexers/fixture/src/lib.rs:11 `write` calls serde_json::to_vec directly; use scryer_plugin_json",
                "indexers/fixture/src/lib.rs:12 `write` calls json!(..).to_string directly; use scryer_plugin_json",
                "indexers/fixture/src/lib.rs:15 `lazy` calls sonic_rs::to_array_iter directly; use scryer_plugin_json",
            ]
        );
    }

    #[test]
    fn text_and_comments_hold_no_call() {
        let source = r##"
// serde_json::from_str("1")
/* serde_json::from_str /* nested */ serde_json::to_vec */
fn quiet<'a>(mark: char) -> &'a str {
    let _ = ('"', '\\'', b'"', 'é', mark == '{');
    let _ = r#"serde_json::from_str("}")"#;
    "serde_json::to_vec \" {"
}
fn loud() { serde_json::value::to_value(1); }
"##;
        assert_eq!(
            check(&[("notifications/fixture/src/lib.rs", source)], &[]),
            [
                "notifications/fixture/src/lib.rs:9 `loud` calls serde_json::value::to_value directly; use scryer_plugin_json"
            ]
        );
    }

    #[test]
    fn tests_are_not_read() {
        let call = "fn read() { serde_json::from_str::<u8>(\"1\").unwrap(); }";
        let library = format!(
            "#[cfg(test)] mod tests;\n#[cfg(all(test, unix))] #[path = \"timing.rs\"] mod timing;\n\
             #[cfg(test)] mod inline {{ {call} }}\n#[test] {call}\n#[cfg(not(test))] mod live;"
        );
        assert_eq!(
            check(
                &[
                    ("lists/fixture/src/lib.rs", &library),
                    ("lists/fixture/src/tests.rs", call),
                    ("lists/fixture/src/tests/more.rs", call),
                    ("lists/fixture/src/timing.rs", call),
                    ("lists/fixture/src/live.rs", call),
                    ("lists/fixture/tests/host.rs", call),
                    ("pdk/fixture/src/lib.rs", call),
                ],
                &[]
            ),
            [
                "lists/fixture/src/live.rs:1 `read` calls serde_json::from_str directly; use scryer_plugin_json"
            ]
        );
    }

    #[test]
    fn an_exemption_covers_its_functions_and_must_be_needed() {
        let call = |name: &str| format!("fn {name}() {{ serde_json::to_string(&1).unwrap(); }}\n");
        let library = [call("scryer_describe"), call("stored"), call("search")].concat();
        let other = call("anything");
        assert_eq!(
            check(
                &[
                    ("indexers/fixture/src/lib.rs", &library),
                    ("indexers/other/src/lib.rs", &other),
                ],
                FIXTURE_EXEMPTIONS
            ),
            [
                "indexers/fixture/src/lib.rs:3 `search` calls serde_json::to_string directly; use scryer_plugin_json"
            ]
        );
        assert_eq!(
            check(
                &[("indexers/fixture/src/lib.rs", &call("stored"))],
                FIXTURE_EXEMPTIONS
            ),
            [
                "the direct JSON exemption for indexers/fixture/src/lib.rs scryer_* (fixture) matches no call; remove it",
                "the direct JSON exemption for indexers/other/  (fixture) matches no call; remove it",
            ]
        );
    }

    #[test]
    fn this_repository_has_no_unlisted_direct_call() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repository root");
        assert_eq!(
            direct_json_violations(root).expect("the guard runs"),
            Vec::<String>::new()
        );
    }
}
