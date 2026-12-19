//! OCR error cleanup for subtitle text.
//!
//! The rules are Subtitle Edit's OCR fix replace lists
//! (`vendor/subtitleedit`, MIT licence, Copyright (c) 2026 Nikolaj Olsson)
//! with this repository's overlay files (`overlay/`) layered on top. Both are
//! turned into static tables at build time.
//!
//! The engine follows Subtitle Edit's `OcrFixReplaceList2` and `OcrFixEngine`
//! for the rule groups the lists define:
//!
//! 1. the line pass: `WholeLines`, `BeginLines`, `EndLines`, `PartialLines`
//!    (word-bounded), `PartialLinesAlways` and `RegularExpressions`, in that
//!    order;
//! 2. the word pass: the text is split into tags, whitespace, words and other
//!    characters, and each word goes through `WholeWords` and
//!    `PartialWordsAlways`, with Subtitle Edit's hard-coded word rules:
//!    ligatures are expanded, a Greek nu is a "v", and the `I`/`1`/`0`/`l`
//!    misread rules give a second whole-word key.
//!
//! Web addresses and file paths are kept out of both passes.
//!
//! Not ported: everything that needs a spell checker (`PartialWords`,
//! `RegularExpressionsIfSpelledCorrectly`, guesses, word splitting, accent
//! restoration, case after a sentence end), and the rules Subtitle Edit runs
//! only for image-matching recognisers.
//!
//! Expressions run on the `regex` crate when it can express them and on
//! `fancy-regex`, with a backtracking limit, when they need lookaround.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::sync::OnceLock;

use aho_corasick::{AhoCorasick, MatchKind};
use image_subtitles::srt::Cue;
use regex::Regex;
use unicode_general_category::{GeneralCategory, get_general_category};

mod engine;
#[cfg(test)]
mod lists;

use engine::Compiled;

/// Which engine a rule's pattern compiled on at build time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engine {
    Plain,
    Fancy,
}

/// One regular expression rule. `pattern` carries the `(?m)` flag; the
/// replacement is in `regex` crate syntax; `literal`, when set, is text every
/// match contains, checked before the expression runs.
struct RegexRule {
    pattern: &'static str,
    engine: Engine,
    replacement: &'static str,
    literal: Option<&'static str>,
}

/// One language's rules. `whole_words` and `whole_lines` are sorted by key;
/// the other groups keep the list order.
struct RuleSet {
    whole_words: &'static [(&'static str, &'static str)],
    partial_words_always: &'static [(&'static str, &'static str)],
    whole_lines: &'static [(&'static str, &'static str)],
    partial_lines_always: &'static [(&'static str, &'static str)],
    partial_lines: &'static [(&'static str, &'static str)],
    begin_lines: &'static [(&'static str, &'static str)],
    end_lines: &'static [(&'static str, &'static str)],
    regexes: &'static [RegexRule],
}

include!(concat!(env!("OUT_DIR"), "/rules.rs"));

/// Longest cue text, in characters, the cleaner rewrites. Longer text is left
/// as it is.
pub const MAX_CUE_CHARS: usize = 4096;

/// Most passes over one cue. Real text settles in one or two.
const MAX_PASSES: usize = 4;

/// Marks a recogniser reads in place of a music note at the start of a sung
/// line.
const NOTE_STARTS: &[&str] = &[
    "/", "f", "J", "j", "S", "I", ">", "»", "*", "?", "!", "£", "$", "+", "#", "♪",
];

/// Marks a recogniser reads in place of a music note at the end of a sung
/// line.
const NOTE_ENDS: &[&str] = &[
    "/", "f", "J", "j", "S", "I", ">", "»", "*", "£", "$", "#", "♪",
];

/// Words that end a line together with a spoken "I" ("So am I", "you and I").
const WORDS_BEFORE_I: &[&str] = &[
    "am", "and", "as", "but", "can", "could", "did", "do", "had", "have", "if", "may", "might",
    "must", "nor", "or", "shall", "should", "than", "that", "was", "what", "when", "where",
    "while", "why", "will", "would",
];

/// Put back the music notes around sung lines in recognised text, where the
/// recogniser has none and reads them as `/`, `f`, `J`, `>` and the like
/// ("f We raise no towers f"). A line changes only when it has such a mark,
/// on its own, at both ends, with words between. For recognised text only:
/// a downloaded subtitle has its notes.
pub fn restore_music_notes(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for (n, line) in text.split('\n').enumerate() {
        if n > 0 {
            out.push('\n');
        }
        out.push_str(&restore_line_notes(line).unwrap_or_else(|| line.to_string()));
    }
    out
}

fn restore_line_notes(line: &str) -> Option<String> {
    let (first, rest) = line.split_once(' ')?;
    let (middle, last) = rest.rsplit_once(' ')?;
    let first_mark = NOTE_STARTS.contains(&first);
    // "/I wake up /": the mark run into the first word.
    let glued = !first_mark && last == "/" && first.len() > 1 && first.starts_with('/');
    if !(first_mark || glued) || !NOTE_ENDS.contains(&last) {
        return None;
    }
    // "I" is also a word. At the start it is a note only before a capital
    // ("I Dear friend /"; "I wake up /" lost its opening note and keeps its
    // "I"). At the end it is a note only when the line opened with a mark
    // that is no word, and never after a word "I" follows in speech.
    if first == "I" && (last == "I" || !middle.chars().next().is_some_and(char::is_uppercase)) {
        return None;
    }
    if last == "I" {
        let before = middle.rsplit(' ').next().unwrap_or_default();
        let before = before.trim_matches(|c: char| !c.is_alphabetic());
        if WORDS_BEFORE_I.contains(&before.to_lowercase().as_str()) {
            return None;
        }
    }
    if !middle.chars().any(char::is_alphabetic) {
        return None;
    }
    Some(if glued {
        format!("♪ {} {middle} ♪", &first[1..])
    } else {
        format!("♪ {middle} ♪")
    })
}

/// Language codes with rules, as Scryer subtitle search sends them.
pub fn languages() -> impl Iterator<Item = &'static str> {
    RULE_SETS.iter().map(|(code, _)| *code)
}

/// The cue after the one being cleaned, which decides whether an `EndLines`
/// rule that adds a full stop applies.
#[derive(Clone, Copy, Debug)]
pub struct Following<'a> {
    /// Next cue start minus this cue's end, in milliseconds.
    pub gap_ms: i64,
    pub text: &'a str,
}

/// Applies one language's rules.
pub struct Cleaner {
    rules: &'static RuleSet,
    /// Words that mark text as written in this cleaner's language, for the
    /// languages that have such a check.
    markers: Option<&'static [&'static str]>,
    compiled: Vec<OnceCell<Option<Compiled>>>,
    /// Finds which `begin_lines` and `partial_lines` keys a text holds in one
    /// pass, instead of one substring search per rule.
    begin_keys: OnceCell<Keys>,
    partial_keys: OnceCell<Keys>,
    /// `whole_words` as a hash map: a word pass looks up every word several
    /// times.
    words: OnceCell<HashMap<&'static str, &'static str>>,
}

/// One rule group's keys in a single automaton.
struct Keys {
    automaton: AhoCorasick,
    /// Rules whose key is empty: every text holds them.
    always: Vec<usize>,
}

impl Keys {
    fn new(table: &[(&str, &str)]) -> Self {
        let always = table
            .iter()
            .enumerate()
            .filter(|(_, (from, _))| from.is_empty())
            .map(|(i, _)| i)
            .collect();
        // An empty key is kept as a pattern that never matches so pattern
        // ids stay rule indices.
        let patterns = table.iter().map(|(from, _)| {
            if from.is_empty() {
                "\u{0}\u{0}\u{0}\u{0}"
            } else {
                from
            }
        });
        Self {
            automaton: AhoCorasick::builder()
                .match_kind(MatchKind::Standard)
                .build(patterns)
                .expect("rule keys build an automaton"),
            always,
        }
    }

    /// Indices of rules at or after `from` whose key `text` holds, ascending.
    fn present(&self, text: &str, from: usize) -> Vec<usize> {
        let mut found: Vec<usize> = self
            .automaton
            .find_overlapping_iter(text)
            .map(|m| m.pattern().as_usize())
            .chain(self.always.iter().copied())
            .filter(|&i| i >= from)
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    /// Visit, in table order, every rule whose key the text holds at the
    /// moment the rule's turn comes, as the one-search-per-rule loop does:
    /// after a rule changes the text, the keys are found again for the rules
    /// after it.
    fn apply(&self, text: &mut String, mut rule: impl FnMut(usize, &mut String) -> bool) {
        let mut next = 0;
        'scan: loop {
            for i in self.present(text, next) {
                if rule(i, text) {
                    next = i + 1;
                    continue 'scan;
                }
            }
            return;
        }
    }
}

impl Cleaner {
    /// The cleaner for a language code, or `None` when there are no rules for
    /// it.
    pub fn for_language(code: &str) -> Option<Self> {
        let code = code.trim().to_ascii_lowercase();
        let (_, rules) = RULE_SETS.iter().find(|(c, _)| *c == code)?;
        Some(Self {
            rules,
            markers: (code == "eng").then_some(ENGLISH_MARKERS),
            compiled: (0..rules.regexes.len()).map(|_| OnceCell::new()).collect(),
            begin_keys: OnceCell::new(),
            partial_keys: OnceCell::new(),
            words: OnceCell::new(),
        })
    }

    /// Clean every cue's text in place and return how many changed. Text that
    /// is plainly in another language is left as it is: these rules would
    /// rewrite its correct words.
    pub fn clean_cues(&self, cues: &mut [Cue]) -> usize {
        if let Some(markers) = self.markers
            && !may_be_language(cues, markers)
        {
            return 0;
        }
        let mut changes = 0;
        for i in 0..cues.len() {
            let cleaned = {
                let following = cues.get(i + 1).map(|next| Following {
                    gap_ms: i64::try_from(next.start_ms)
                        .unwrap_or(i64::MAX)
                        .saturating_sub(i64::try_from(cues[i].end_ms).unwrap_or(i64::MAX)),
                    text: &next.text,
                });
                self.clean_text(&cues[i].text, following)
            };
            if cleaned != cues[i].text {
                cues[i].text = cleaned;
                changes += 1;
            }
        }
        changes
    }

    /// Clean one cue's text.
    pub fn clean_text(&self, text: &str, following: Option<Following<'_>>) -> String {
        let length = text.chars().count();
        if length == 0 || length > MAX_CUE_CHARS || has_tag_inside_word(text) {
            return text.to_string();
        }
        // One rule's output can be another's input ("~ [-- / x" becomes
        // "- [-- / x", whose "/" reads as "I" only once the dash is a dash),
        // so the passes repeat until the text settles. Cleaning the result
        // again then changes nothing.
        let mut cleaned = text.to_string();
        for _ in 0..MAX_PASSES {
            let next = self.fix_outside_addresses(&cleaned, following);
            // A rule set cannot make text grow without bound; if it ever
            // does, keep the original.
            if next.chars().count() > length * 2 + 256 {
                return text.to_string();
            }
            if next == cleaned {
                break;
            }
            cleaned = next;
        }
        cleaned
    }

    /// One line pass and word pass, as Subtitle Edit's `FixOcrErrors` runs
    /// them: a web address or a file path ("a/bum" in a query) can look like a
    /// misread, so the text around each one is cleaned on its own and the
    /// address is kept.
    fn fix_outside_addresses(&self, text: &str, following: Option<Following<'_>>) -> String {
        let fix = |part: &str| self.fix_words(&self.fix_lines(part, following));
        // Every address form holds a slash, except a bare "www." name.
        let bare_name = text
            .as_bytes()
            .windows(4)
            .any(|window| window.eq_ignore_ascii_case(b"www."));
        if !bare_name && !text.contains(['/', '\\']) {
            return fix(text);
        }
        let mut out = String::with_capacity(text.len());
        let mut start = 0;
        for found in addresses(text) {
            let address = &text[found.clone()];
            if found.start > start {
                // The line pass drops a line break at the end of its text;
                // one before an address stays.
                let part = &text[start..found.start];
                let body = part.trim_end_matches(['\r', '\n']);
                out.push_str(&fix(body));
                out.push_str(&part[body.len()..]);
            }
            out.push_str(address);
            start = found.end;
        }
        if start == 0 {
            return fix(text);
        }
        if start < text.len() {
            out.push_str(&fix(&text[start..]));
        }
        out
    }

    fn regex(&self, index: usize) -> Option<&Compiled> {
        self.compiled[index]
            .get_or_init(|| {
                let rule = &self.rules.regexes[index];
                match rule.engine {
                    Engine::Plain => engine::plain(rule.pattern).ok().map(Compiled::Plain),
                    Engine::Fancy => engine::fancy(rule.pattern).ok().map(Compiled::Fancy),
                }
            })
            .as_ref()
    }

    /// Subtitle Edit's `FixOcrErrorViaLineReplaceList`, without the
    /// spell-checked expressions.
    fn fix_lines(&self, input: &str, following: Option<Following<'_>>) -> String {
        if let Some(to) = lookup(self.rules.whole_lines, input) {
            return to.to_string();
        }
        let mut rest = input;
        let mut pre = String::new();
        if let Some(stripped) = rest.strip_prefix("<i>") {
            pre.push_str("<i>");
            rest = stripped;
        }
        while rest.chars().count() > 1 {
            let first = rest.chars().next().expect("non-empty");
            if !" -\"['¶(".contains(first) {
                break;
            }
            pre.push(first);
            rest = &rest[first.len_utf8()..];
        }
        if let Some(stripped) = rest.strip_prefix("<i>") {
            pre.push_str("<i>");
            rest = stripped;
        }

        let begin_keys = self
            .begin_keys
            .get_or_init(|| Keys::new(self.rules.begin_lines));
        let mut joined = String::with_capacity(input.len() + 2);
        for line in split_to_lines(rest) {
            let mut s = line.to_string();
            begin_keys.apply(&mut s, |i, s| {
                let (from, to) = self.rules.begin_lines[i];
                if !s.contains(from) {
                    return false;
                }
                let before = s.clone();
                if let Some(tail) = s.strip_prefix(from) {
                    *s = format!("{to}{tail}");
                }
                for mark in [". ", "! ", "? "] {
                    *s = s.replace(&format!("{mark}{from}"), &format!("{mark}{to}"));
                }
                let quoted = format!("\"{from}");
                if s.starts_with(&quoted) && !from.starts_with('"') {
                    *s = s.replace(&quoted, &format!("\"{to}"));
                }
                *s != before
            });
            joined.push_str(&s);
            joined.push('\n');
        }
        let mut text = pre + joined.trim_end_matches(['\r', '\n']);

        let mut post = "";
        if text.ends_with("</i>") {
            text.truncate(text.len() - 4);
            post = "</i>";
        }
        for (from, to) in self.rules.end_lines {
            if text.ends_with(from) && !skip_add_line_ending(from, to, following) {
                text.truncate(text.len() - from.len());
                text.push_str(to);
            }
        }
        text.push_str(post);

        let partial_keys = self
            .partial_keys
            .get_or_init(|| Keys::new(self.rules.partial_lines));
        partial_keys.apply(&mut text, |i, text| {
            let (from, to) = self.rules.partial_lines[i];
            if !text.contains(from) {
                return false;
            }
            let replaced = replace_word(text, from, to);
            let changed = replaced != *text;
            *text = replaced;
            changed
        });
        for (from, to) in self.rules.partial_lines_always {
            if text.contains(from) {
                text = text.replace(from, to);
            }
        }
        for (index, rule) in self.rules.regexes.iter().enumerate() {
            if rule.literal.is_some_and(|literal| !text.contains(literal)) {
                continue;
            }
            let replaced = match self.regex(index) {
                Some(Compiled::Plain(regex)) => regex.replace_all(&text, rule.replacement),
                // Hitting the backtracking limit skips the rule for this text.
                Some(Compiled::Fancy(regex)) => {
                    match regex.try_replacen(&text, 0, rule.replacement) {
                        Ok(replaced) => replaced,
                        Err(_) => continue,
                    }
                }
                None => continue,
            };
            if let Cow::Owned(replaced) = replaced {
                text = replaced;
            }
        }
        text
    }

    /// Subtitle Edit's word pass: split the text and run each word through
    /// `FixCommonWordErrors`.
    fn fix_words(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for (kind, part) in split_line(text) {
            if kind == Part::Word {
                out.push_str(&self.fix_word(part));
            } else {
                out.push_str(part);
            }
        }
        out
    }

    /// Subtitle Edit's `FixCommonWordErrors`, without its apostrophe
    /// straightening: a downloaded subtitle keeps its typography, and
    /// recognised text is straightened before cleanup.
    fn fix_word(&self, input: &str) -> String {
        let words = self.words();
        let mut expanded = None;
        // A ligature can stand for a misread rather than its letters, so a
        // whole-word rule for the exact spelling wins over the expansion.
        if input.contains(|c| ('\u{fb00}'..='\u{fb04}').contains(&c)) {
            let (word, pre, post) = strip_affixes(input);
            if let Some(to) = words.get(input) {
                return (*to).to_string();
            }
            if let Some(result) = self.replace_word_lookup(&pre, &word, &post) {
                return result;
            }
            expanded = Some(expand_ligatures(input));
        }
        // A Greek nu in a word of a language without a Greek list is a "v".
        if expanded.as_deref().unwrap_or(input).contains('\u{3bd}') {
            expanded = Some(expanded.as_deref().unwrap_or(input).replace('\u{3bd}', "v"));
        }
        let input = expanded.as_deref().unwrap_or(input);
        let (whole, whole_pre, whole_post) = strip_affixes(input);
        if !whole.is_empty()
            && let Some(result) = self.replace_word_lookup(&whole_pre, &whole, &whole_post)
        {
            return result;
        }
        let mut word = input.to_string();
        for (from, to) in self.rules.partial_words_always {
            if word.contains(from) {
                word = word.replace(from, to);
            }
        }
        let (mut word, pre, post) = strip_affixes(&word);
        if word.is_empty() {
            return format!("{pre}{word}{post}");
        }
        if word.contains('?')
            && let Some(found) = question_regex().find(&word)
        {
            let first = word[found.start()..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
            word.insert(found.start() + first + 1, ' ');
        }
        if let Some(result) = self.replace_word_lookup(&pre, &word, &post) {
            return result;
        }
        // The usual misreads inside a word ("I" or "1" for "l" after a
        // lowercase letter, "0" for "o", "l" for "I" in a capitalised word)
        // give a second key for the whole-word rules. The word itself is kept
        // when no rule has that key.
        let first = i_or_1_in_lowercase_word(&word);
        let zero = zero_in_lowercase_word(&first);
        let again = i_or_1_in_lowercase_word(&zero);
        let read = lowercase_l_in_uppercase_word(&again);
        if *read != *word
            && let Some(result) = self.replace_word_lookup(&pre, &read, &post)
        {
            return result;
        }
        format!("{pre}{word}{post}")
    }

    fn words(&self) -> &HashMap<&'static str, &'static str> {
        self.words
            .get_or_init(|| self.rules.whole_words.iter().copied().collect())
    }

    /// Subtitle Edit's `GetReplaceWord`.
    fn replace_word_lookup(&self, pre: &str, word: &str, post: &str) -> Option<String> {
        let words = self.words();
        let lookup =
            |table: &HashMap<&'static str, &'static str>, key: &str| table.get(key).copied();
        if pre.is_empty() && post.is_empty() {
            return lookup(words, word).map(str::to_string);
        }
        if let Some(to) = lookup(words, &format!("{pre}{word}{post}")) {
            return Some(to.to_string());
        }
        if let Some(to) = lookup(words, &format!("{pre}{word}")) {
            return Some(format!("{to}{post}"));
        }
        if let Some(to) = lookup(words, &format!("{word}{post}")) {
            return Some(format!("{pre}{to}"));
        }
        lookup(words, word).map(|to| format!("{pre}{to}{post}"))
    }
}

fn lookup(table: &'static [(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    table
        .binary_search_by(|(k, _)| (*k).cmp(key))
        .ok()
        .map(|i| table[i].1)
}

fn question_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"\S\?[A-ZÆØÅÄÖÉÈÀÙÂÊÎÔÛËÏa-zæøåäöéèàùâêîôûëï]").expect("valid expression")
    })
}

/// Subtitle Edit's `Address`: a quoted path with spaces, or a URL, bare
/// domain, drive, UNC, relative or absolute path, or a directory and file
/// name. Its look-aheads that only read characters the match takes anyway
/// are part of the match here; the look-behind before an unquoted address
/// and the file-name look-ahead after a directory are checked by
/// `addresses`, so the search runs in linear time.
fn address_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i)["“](?:(?:[a-z]:[/\\]|\\\\|(?:\.{1,2}|~)[/\\])[^"”\r\n]+"#,
            r#"|/[\w.-]{3,}/[\w.-][\w./-][^"”\r\n]*)["”]"#,
            r#"|(?:[a-z][a-z0-9+.-]*://|www\.|[\w.-]+\.[a-z]{2,}/|[a-z]:[/\\]|\\\\|(?:\.{1,2}|~)[/\\])[^\s<>"“”]+"#,
            r#"|//\w[^\s<>"“”]*|/[\w.-]{3,}/[\w.-][\w./-][^\s<>"“”]*|\\[\w'’-]+\.\w[^\s<>"“”]*"#,
            r#"|[\w.-]+[/\\][^\s<>"“”]+"#,
        ))
        .expect("valid expression")
    })
}

/// The unquoted forms of `address_regex` other than a directory and file
/// name, anchored: an unquoted match that does not start with one of them
/// is a directory and file name.
fn address_head_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i)^(?:[a-z][a-z0-9+.-]*://|www\.|[\w.-]+\.[a-z]{2,}/|[a-z]:[/\\]|\\\\"#,
            r#"|(?:\.{1,2}|~)[/\\]|//\w|/[\w.-]{3,}/[\w.-][\w./-]|\\[\w'’-]+\.\w)"#,
        ))
        .expect("valid expression")
    })
}

/// .NET `\w`: a letter, a non-spacing mark, a decimal digit or a connector.
fn is_word_char(c: char) -> bool {
    is_letter(c)
        || matches!(
            get_general_category(c),
            GeneralCategory::NonspacingMark
                | GeneralCategory::DecimalNumber
                | GeneralCategory::ConnectorPunctuation
        )
}

/// A character `(?<![\w/\\])` turns an unquoted address down after.
fn ends_a_word(c: char) -> bool {
    is_word_char(c) || c == '/' || c == '\\'
}

/// Whether a match of `address_regex` at `start..end` stands as an address.
fn is_address(text: &str, start: usize, end: usize) -> bool {
    let found = &text[start..end];
    if found.starts_with(['"', '“']) {
        return true;
    }
    if text[..start].chars().next_back().is_some_and(ends_a_word) {
        return false;
    }
    if address_head_regex().is_match(found) {
        return true;
    }
    // `[\w.-]+[/\\](?=[^\s<>"]*\.\w+)`: the directory is the longest run of
    // name characters and its slash, and a file name follows.
    let directory = found
        .char_indices()
        .find(|&(_, c)| c == '/' || c == '\\')
        .map_or(found.len(), |(at, _)| at + 1);
    let mut run = text[start + directory..]
        .chars()
        .take_while(|&c| !c.is_whitespace() && !matches!(c, '<' | '>' | '"'))
        .peekable();
    while let Some(c) = run.next() {
        if c == '.' && run.peek().is_some_and(|&n| is_word_char(n)) {
            return true;
        }
    }
    false
}

/// The byte ranges of the addresses in `text`.
fn addresses(text: &str) -> Vec<std::ops::Range<usize>> {
    let regex = address_regex();
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(candidate) = regex.find_at(text, at) {
        let (start, end) = (candidate.start(), candidate.end());
        if is_address(text, start, end) {
            found.push(start..end);
            at = end;
            continue;
        }
        // Every later start inside the same run of name characters fails
        // the look-behind, so the search resumes where one could pass: after
        // a character that ends no word, or at a quote.
        let mut previous = None;
        at = text[start..]
            .char_indices()
            .find(|&(offset, c)| {
                let resumes = offset > 0
                    && (matches!(c, '"' | '“') || previous.is_some_and(|p| !ends_a_word(p)));
                previous = Some(c);
                resumes
            })
            .map_or(text.len() + 1, |(offset, _)| start + offset);
        if at > text.len() {
            break;
        }
    }
    found
}

/// Lines split on `\r\n`, `\r` or `\n`.
fn split_to_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                lines.push(&text[start..i]);
                i += if bytes.get(i + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                start = i;
            }
            b'\n' => {
                lines.push(&text[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    lines.push(&text[start..]);
    lines
}

/// Subtitle Edit's `SkipAddLineEnding`: do not add a full stop when the next
/// cue follows within 600 ms and starts with a lower-case letter, since the
/// sentence runs on.
fn skip_add_line_ending(from: &str, to: &str, following: Option<Following<'_>>) -> bool {
    if !to.ends_with('.') || from.ends_with('.') {
        return false;
    }
    let Some(next) = following else {
        return false;
    };
    if next.gap_ms > 600 {
        return false;
    }
    let Some(first) = remove_tags(next.text).chars().next() else {
        return false;
    };
    is_letter(first) && first.to_lowercase().eq(std::iter::once(first))
}

/// Text without `<...>` and `{\...}` tags.
fn remove_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c == '<'
            && let Some(end) = rest.find('>')
        {
            rest = &rest[end + 1..];
            continue;
        }
        if rest.starts_with("{\\")
            && let Some(end) = rest.find('}')
        {
            rest = &rest[end + 1..];
            continue;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out.trim_start().to_string()
}

fn is_letter(c: char) -> bool {
    use GeneralCategory::*;
    matches!(
        get_general_category(c),
        UppercaseLetter | LowercaseLetter | TitlecaseLetter | ModifierLetter | OtherLetter
    )
}

/// .NET `char.IsLetterOrDigit`: a letter or a decimal digit.
fn is_letter_or_digit(c: char) -> bool {
    is_letter(c) || get_general_category(c) == GeneralCategory::DecimalNumber
}

/// .NET `char.IsPunctuation`: any punctuation category.
fn is_punctuation(c: char) -> bool {
    use GeneralCategory::*;
    matches!(
        get_general_category(c),
        ConnectorPunctuation
            | DashPunctuation
            | OpenPunctuation
            | ClosePunctuation
            | InitialPunctuation
            | FinalPunctuation
            | OtherPunctuation
    )
}

const WORD_SEPARATORS: &str = " ¡¿<>-\"”“()[]'‘`´¶♪¿¡.…—!?,:;/";

fn is_boundary(c: char) -> bool {
    is_punctuation(c) || c.is_whitespace() || WORD_SEPARATORS.contains(c)
}

/// Subtitle Edit's `ReplaceWord`: replace `word` with `new_word` where it
/// stands as a whole word, a boundary being the text's start or end,
/// punctuation, whitespace or one of Subtitle Edit's separators. A key that
/// starts with a space needs no boundary before it, and a replacement that
/// ends with a space needs none after.
fn replace_word(text: &str, word: &str, new_word: &str) -> String {
    if text.is_empty() || word.is_empty() || !text.contains(word) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut append_from = 0usize;
    for (i, c) in text.char_indices() {
        if i >= append_from && text[i..].starts_with(word) {
            let start_ok = i == 0
                || text[..i].chars().next_back().is_some_and(is_boundary)
                || word.starts_with(' ');
            let end = i + word.len();
            let end_ok = end == text.len()
                || text[end..].chars().next().is_some_and(is_boundary)
                || new_word.ends_with(' ');
            if start_ok && end_ok {
                out.push_str(new_word);
                append_from = end;
            }
        }
        if i >= append_from {
            out.push(c);
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Tag,
    Whitespace,
    Word,
    Special,
}

/// English words that are rare in the other languages subtitles come in
/// (`to`, `of`, `we`, `my`, `he` and the like are common words elsewhere too).
const ENGLISH_MARKERS: &[&str] = &[
    "about", "and", "are", "can", "could", "don't", "get", "gonna", "have", "him", "his", "how",
    "i'm", "if", "it's", "just", "know", "like", "not", "out", "right", "she", "she's", "that",
    "that's", "the", "there", "they", "think", "this", "what", "when", "why", "with", "would",
    "yeah", "you", "your",
];

/// Fewer words than this say too little about the language of a text.
const LANGUAGE_CHECK_MIN_WORDS: usize = 200;

/// Whether the cues may be in the language `markers` belong to: false only
/// when they hold enough words and under 3% of them are markers. Dialogue in
/// that language runs well above that share, and other languages well below.
fn may_be_language(cues: &[Cue], markers: &[&str]) -> bool {
    let mut words = 0usize;
    let mut marked = 0usize;
    let mut word = String::new();
    let mut count = |word: &mut String| {
        if !word.is_empty() {
            words += 1;
            if markers.contains(&word.as_str()) {
                marked += 1;
            }
            word.clear();
        }
    };
    for cue in cues {
        let mut tag_end = None;
        for c in cue.text.chars() {
            match (tag_end, c) {
                (None, '<') => tag_end = Some('>'),
                (None, '{') => tag_end = Some('}'),
                (Some(end), c) if c == end => tag_end = None,
                (Some(_), _) => {}
                (None, c) if c.is_alphabetic() => word.extend(c.to_lowercase()),
                (None, '\'' | '\u{2019}') if !word.is_empty() => word.push('\''),
                (None, _) => count(&mut word),
            }
        }
        count(&mut word);
    }
    words < LANGUAGE_CHECK_MIN_WORDS || marked * 100 >= words * 3
}

/// The byte length of the tag `text` starts with, if it starts with one.
fn tag_len(text: &str) -> Option<usize> {
    let end = match text.chars().next()? {
        '<' => '>',
        '{' => '}',
        _ => return None,
    };
    text.find(end).map(|i| i + 1)
}

/// Whether a tag sits between two letters or digits, as in per-letter
/// karaoke colouring (`C</font><font color="#fff">l</font>ub`). The rules
/// would read such a letter as a word of its own.
fn has_tag_inside_word(text: &str) -> bool {
    let mut previous = None;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if tag_len(rest).is_some() {
            while let Some(len) = tag_len(rest) {
                rest = &rest[len..];
            }
            if previous.is_some_and(is_letter_or_digit)
                && rest.chars().next().is_some_and(is_letter_or_digit)
            {
                return true;
            }
            previous = None;
            continue;
        }
        previous = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    false
}

/// Subtitle Edit's `OcrFixEngine.SplitLine`.
fn split_line(line: &str) -> Vec<(Part, &str)> {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < line.len() {
        let rest = &line[i..];
        let c = rest.chars().next().expect("in bounds");
        if c == '<'
            && let Some(end) = rest[1..].find('>')
        {
            let len = end + 2;
            parts.push((Part::Tag, &rest[..len]));
            i += len;
            continue;
        }
        if rest.starts_with("{\\")
            && let Some(end) = rest.find('}')
        {
            parts.push((Part::Tag, &rest[..=end]));
            i += end + 1;
            continue;
        }
        if c.is_whitespace() {
            let len = rest
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(rest.len());
            parts.push((Part::Whitespace, &rest[..len]));
            i += len;
            continue;
        }
        if is_letter_or_digit(c) {
            let len = rest
                .find(|c: char| !(is_letter_or_digit(c) || c == '\'' || c == '’' || c == '-'))
                .unwrap_or(rest.len());
            parts.push((Part::Word, &rest[..len]));
            i += len;
            continue;
        }
        let mut len = c.len_utf8();
        while let Some(next) = rest[len..].chars().next() {
            if is_letter_or_digit(next)
                || next.is_whitespace()
                || next == '<'
                || rest[len..].starts_with("{\\")
            {
                break;
            }
            len += next.len_utf8();
        }
        parts.push((Part::Special, &rest[..len]));
        i += len;
    }
    parts
}

/// Subtitle Edit's `StripAffixes`: split leading `-`, `.`, `"`, `(` and
/// italic tags, and trailing punctuation and italic tags, off a word.
fn strip_affixes(input: &str) -> (String, String, String) {
    let mut word = input;
    let mut pre = String::new();
    let mut post = String::new();
    let long = |w: &str, n: usize| w.chars().count() > n;
    if let Some(rest) = word.strip_prefix("<i>") {
        pre.push_str("<i>");
        word = rest;
    }
    while long(word, 1) && word.starts_with('\n') {
        pre.push('\n');
        word = &word[1..];
    }
    for mark in ['-', '.', '"'] {
        while long(word, 1) && word.starts_with(mark) {
            pre.push(mark);
            word = &word[1..];
        }
    }
    if long(word, 1) && word.starts_with('(') {
        pre.push('(');
        word = &word[1..];
    }
    if let Some(rest) = word.strip_prefix("<i>") {
        pre.push_str("<i>");
        word = rest;
    }
    while long(word, 1) && word.ends_with('\n') {
        post.insert(0, '\n');
        word = &word[..word.len() - 1];
    }
    if let Some(rest) = word.strip_suffix("</i>") {
        post.insert_str(0, "</i>");
        word = rest;
    }
    while long(word, 1) {
        let last = word.chars().next_back().expect("non-empty");
        if !"\".,!?)]:;".contains(last) {
            break;
        }
        post.insert(0, last);
        word = &word[..word.len() - last.len_utf8()];
    }
    if let Some(rest) = word.strip_suffix("</i>") {
        post.insert_str(0, "</i>");
        word = rest;
    }
    (word.to_string(), pre, post)
}

fn expand_ligatures(word: &str) -> String {
    let mut out = String::with_capacity(word.len() + 4);
    for c in word.chars() {
        match c {
            '\u{fb00}' => out.push_str("ff"),
            '\u{fb01}' => out.push_str("fi"),
            '\u{fb02}' => out.push_str("fl"),
            '\u{fb03}' => out.push_str("ffi"),
            '\u{fb04}' => out.push_str("ffl"),
            other => out.push(other),
        }
    }
    out
}

/// The lowercase letters Subtitle Edit's in-word misread rules look after.
fn is_rule_lowercase(c: char) -> bool {
    c.is_ascii_lowercase() || "æøåöäéèàùâêîôûëï".contains(c)
}

fn is_decimal(c: char) -> bool {
    get_general_category(c) == GeneralCategory::DecimalNumber
}

/// `^\d+.+\d$`: a number with something inside it, as "10:30" or "3x4".
fn starts_and_ends_with_number(word: &[char]) -> bool {
    word.len() >= 3 && is_decimal(word[0]) && is_decimal(word[word.len() - 1])
}

/// `^#?[\dA-Fa-f]+$`.
fn is_hex_number(word: &[char]) -> bool {
    let digits = word.strip_prefix(&['#']).unwrap_or(word);
    !digits.is_empty()
        && digits
            .iter()
            .all(|&c| is_decimal(c) || c.is_ascii_hexdigit())
}

/// Subtitle Edit's `FixIor1InsideLowerCaseWord`: an "I" or "1" after a
/// lowercase letter is an "l" ("heIp", "he1p"), except in Mc and Mac names.
fn i_or_1_in_lowercase_word(word: &str) -> Cow<'_, str> {
    if !word.chars().skip(1).any(|c| c == 'I' || c == '1') {
        return Cow::Borrowed(word);
    }
    let mut w: Vec<char> = word.chars().collect();
    if starts_and_ends_with_number(&w)
        || w.iter().any(|c| ('2'..='9').contains(c))
        || is_hex_number(&w)
        || !w.iter().skip(1).any(|&c| c == 'I' || c == '1')
    {
        return Cow::Borrowed(word);
    }
    let mut from = 0;
    while let Some(at) = (from..w.len().saturating_sub(1))
        .find(|&i| is_rule_lowercase(w[i]) && matches!(w[i + 1], 'I' | '1'))
    {
        let name = w[at + 1] == 'I'
            && ((at >= 1 && w[at - 1..=at] == ['M', 'c'])
                || (at >= 2 && w[at - 2..=at] == ['M', 'a', 'c']));
        if !name {
            w[at + 1] = 'l';
        }
        from = at + 1;
    }
    Cow::Owned(w.into_iter().collect())
}

/// Subtitle Edit's `Fix0InsideLowerCaseWord`: a "0" next to a lowercase
/// letter is an "o" ("g0od", "s0on"), unless the word holds another digit,
/// reads as a time ("10am") or is a hex number.
fn zero_in_lowercase_word(word: &str) -> Cow<'_, str> {
    if !word.chars().skip(1).any(|c| c == '0') {
        return Cow::Borrowed(word);
    }
    let mut w: Vec<char> = word.chars().collect();
    if starts_and_ends_with_number(&w)
        || w.iter().any(|c| ('1'..='9').contains(c))
        || ["a.m", "p.m", "am", "pm"]
            .iter()
            .any(|end| word.ends_with(end))
        || is_hex_number(&w)
        || !w.iter().skip(1).any(|&c| c == '0')
    {
        return Cow::Borrowed(word);
    }
    while let Some(at) =
        (0..w.len().saturating_sub(1)).find(|&i| is_rule_lowercase(w[i]) && w[i + 1] == '0')
    {
        w[at + 1] = 'o';
    }
    let mut from = 0;
    while let Some(at) =
        (from..w.len().saturating_sub(1)).find(|&i| w[i] == '0' && is_rule_lowercase(w[i + 1]))
    {
        if at == 0 || !('1'..='9').contains(&w[at - 1]) {
            w[at] = 'o';
        }
        from = at + 1;
    }
    Cow::Owned(w.into_iter().collect())
}

/// Subtitle Edit's `FixLowerCaseLInsideUpperCaseWord`: in a word of
/// capitals, an "l" is an "I" ("SCARLETTl").
fn lowercase_l_in_uppercase_word(word: &str) -> Cow<'_, str> {
    let capitals = |c: char| c == 'l' || c.to_uppercase().eq(std::iter::once(c));
    if !word.contains('l')
        || word.chars().count() <= 3
        || word.contains(['<', '>', '\''])
        || !word.chars().all(capitals)
    {
        return Cow::Borrowed(word);
    }
    Cow::Owned(word.replace('l', "I"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eng() -> Cleaner {
        Cleaner::for_language("eng").unwrap()
    }

    #[test]
    fn languages_cover_the_upstream_lists_under_scryer_codes() {
        let codes: Vec<_> = languages().collect();
        for code in [
            "eng", "fra", "deu", "nld", "nor", "pob", "por", "ea", "spa", "hrv", "srp",
        ] {
            assert!(codes.contains(&code), "{code}");
        }
        assert!(Cleaner::for_language(" ENG ").is_some());
        assert!(Cleaner::for_language("jpn").is_none());
        assert!(Cleaner::for_language("fre").is_none(), "search codes only");
    }

    #[test]
    fn every_regex_compiles_on_its_engine_and_lookaround_rules_are_kept() {
        let mut fancy = 0;
        for (code, rules) in RULE_SETS {
            for rule in rules.regexes {
                let compiled = match rule.engine {
                    Engine::Plain => engine::plain(rule.pattern).is_ok(),
                    Engine::Fancy => {
                        fancy += 1;
                        engine::fancy(rule.pattern).is_ok()
                    }
                };
                assert!(compiled, "{code}: {}", rule.pattern);
            }
        }
        assert!(fancy > 200, "{fancy} lookaround rules");
    }

    #[test]
    fn lookaround_rules_apply() {
        // Upstream eng: `\bWont (?=(?:you|he|she|it|we|they)\b)` -> "Won't ".
        assert_eq!(eng().clean_text("Wont you come?", None), "Won't you come?");
        assert_eq!(eng().clean_text("Wont go.", None), "Wont go.");
    }

    #[test]
    fn a_runaway_lookaround_match_is_an_error_not_a_hang() {
        let regex = engine::fancy(r"^(?:a|a)*(?<!b)c").unwrap();
        let text = "a".repeat(64) + "!";
        assert!(regex.try_replacen(&text, 0, "x").is_err());
        assert!(matches!(
            engine::compile(&"a".repeat(engine::MAX_PATTERN_BYTES + 1)),
            Err(engine::CompileError::TooLong(_))
        ));
    }

    /// Apply `table` the way the line passes do with one substring search
    /// per rule, through `Keys`.
    fn apply_keys(table: &[(&str, &str)], text: &str) -> String {
        let mut text = text.to_string();
        Keys::new(table).apply(&mut text, |i, text| {
            let (from, to) = table[i];
            let replaced = text.replace(from, to);
            let changed = replaced != *text;
            *text = replaced;
            changed
        });
        text
    }

    #[test]
    fn keys_apply_rules_in_table_order_to_the_current_text() {
        let table = [("ab", "c"), ("cd", "e"), ("e", "ab")];
        // "ab" makes "cd" for the rule after it, which makes "e" for the
        // rule after that; "ab" written back by the third rule is not
        // revisited, as the earlier rule's turn has passed.
        assert_eq!(apply_keys(&table, "abd"), "ab");
        // A key that appears only after its rule's turn is left alone.
        assert_eq!(apply_keys(&[("cd", "e"), ("ab", "c")], "abd"), "cd");
        // Overlapping keys are each found.
        assert_eq!(apply_keys(&[("aa", "b"), ("ab", "x")], "aab"), "bb");
        assert_eq!(apply_keys(&[("ab", "x"), ("aa", "b")], "aab"), "ax");
        assert_eq!(apply_keys(&table, "plain"), "plain");
    }

    #[test]
    fn tables_are_sorted_for_lookup() {
        for (code, rules) in RULE_SETS {
            for table in [rules.whole_words, rules.whole_lines] {
                assert!(table.windows(2).all(|w| w[0].0 < w[1].0), "{code}");
            }
        }
    }

    #[test]
    fn whole_word_rules_apply_with_affixes() {
        // Upstream eng: "Iike" -> "like".
        assert_eq!(lookup(eng().rules.whole_words, "Iike"), Some("like"));
        assert_eq!(eng().clean_text("I Iike it.", None), "I like it.");
        assert_eq!(eng().clean_text("-Iike...", None), "-like...");
        assert_eq!(eng().clean_text("<i>Iike</i>", None), "<i>like</i>");
    }

    #[test]
    fn the_overlay_bar_rule_fixes_a_standalone_capital_i() {
        assert_eq!(eng().clean_text("| know.", None), "I know.");
        assert_eq!(eng().clean_text("|'m here.", None), "I'm here.");
        assert_eq!(eng().clean_text("- | said so.", None), "- I said so.");
    }

    #[test]
    fn typographic_quotes_in_correct_text_are_kept() {
        // Cleanup also runs on downloaded subtitles, where these are right.
        for text in [
            "I’m “here”.",
            "‘Cause it’s late.",
            "“Rock ’n’ roll,” she said.",
        ] {
            assert_eq!(eng().clean_text(text, None), text);
        }
    }

    #[test]
    fn overlay_keeps_correct_words_upstream_respells() {
        for text in [
            "Where d'you get this?",
            "D'you understand me?",
            "He's an actor, dumbass!",
            "The flyboy is late.",
            "I made lasagna.",
            "{\\an8}gu ru yuu",
            "Yuu to kimi",
            "That's why Episode 1 made me nervous.",
            "Chapter 1 was long.",
        ] {
            assert_eq!(eng().clean_text(text, None), text);
        }
    }

    #[test]
    fn music_notes_misread_at_both_ends_are_restored() {
        for (read, restored) in [
            ("f We raise no towers f", "♪ We raise no towers ♪"),
            (
                "I Dear friend across the river /",
                "♪ Dear friend across the river ♪",
            ),
            (
                "/So come across the river /",
                "♪ So come across the river ♪",
            ),
            ("* Come on, get up >", "♪ Come on, get up ♪"),
            ("£ To fight and... f", "♪ To fight and... ♪"),
            (
                "[SINGING]\nJ Look out for yourself J",
                "[SINGING]\n♪ Look out for yourself ♪",
            ),
        ] {
            assert_eq!(restore_music_notes(read), restored);
        }
    }

    #[test]
    fn lines_without_a_note_mark_at_both_ends_keep_their_text() {
        for text in [
            "I know what I said.",
            "I said it was I",
            "f",
            "/ /",
            "> > >",
            "- Who's there?\n- It's me.",
            "I can do it, J.",
            // A lost opening note: the "I" is the singer's.
            "I wake up /",
            "I love you J",
            // A lost closing note: so is this one.
            "f Here am I",
            "/ It's just you and I",
            "J Wiser than I",
            "Run to the end",
        ] {
            assert_eq!(restore_music_notes(text), text, "{text:?}");
        }
    }

    #[test]
    fn formatting_and_correct_text_survive() {
        for text in [
            "<i>I know what you did.</i>",
            "{\\an8}MAN: Over here!",
            "♪ I can see it now ♪",
            "- Who's there?\n- It's me.",
            "Wait... What?",
            "...and then it stopped.",
            "Meet me at 10:30 on the 12th.",
            "It costs $1,500, Mr. Harbor.",
            "WE'RE NOT LEAVING.",
            "[DOOR CLOSES]",
            "(SIGHS) Fine.",
            "Synthetic Harbor, 1999.",
        ] {
            assert_eq!(eng().clean_text(text, None), text);
        }
    }

    #[test]
    fn overlay_still_reads_a_lone_l_before_a_verb_as_i() {
        assert_eq!(eng().clean_text("And l know it.", None), "And I know it.");
        assert_eq!(eng().clean_text("So l made it.", None), "So I made it.");
    }

    #[test]
    fn spaced_ellipses_are_kept_and_a_spaced_full_stop_closes_up() {
        for text in [
            "Wait . . . what?",
            "Well. . . no.",
            "But<font size=\"130\">. . .</font>",
        ] {
            assert_eq!(eng().clean_text(text, None), text);
        }
        assert_eq!(
            eng().clean_text("It's late . Go home.", None),
            "It's late. Go home."
        );
    }

    #[test]
    fn a_tag_inside_a_word_leaves_the_cue_alone() {
        for text in [
            "<font color=\"#aaaaaa\">C</font><font color=\"#bbbbbb\">l</font>ub",
            "C{*\\fax0.02}l{*\\fax0.03}ub",
            "C<b>l</b>ub",
        ] {
            assert_eq!(eng().clean_text(text, None), text);
        }
        // A tag at a word boundary does not count.
        assert_eq!(
            eng().clean_text("<font color=\"#aaaaaa\">l</font> can see", None),
            "<font color=\"#aaaaaa\">I</font> can see"
        );
        assert_eq!(eng().clean_text("{\\an8}l know.", None), "{\\an8}I know.");
    }

    fn cues_of(lines: &[&str], repeat: usize) -> Vec<Cue> {
        (0..repeat)
            .flat_map(|_| lines.iter())
            .enumerate()
            .map(|(i, text)| Cue {
                start_ms: i as u64 * 2_000,
                end_ms: i as u64 * 2_000 + 1_500,
                text: (*text).to_string(),
            })
            .collect()
    }

    #[test]
    fn english_rules_leave_text_in_another_language_alone() {
        let french = [
            "Je l'ai vu hier soir, il est parti !",
            "On doit pas en parler, mais c'est vrai.",
            "Tout ce dont nous avons besoin, c'est l'argent.",
            "Tu es à l'heure, comme toujours.",
        ];
        let mut cues = cues_of(&french, 12);
        let before = cues.clone();
        assert_eq!(eng().clean_cues(&mut cues), 0);
        assert_eq!(cues, before);
        // Dialogue in English is cleaned.
        let english = [
            "l know what you did, and | think it's fine.",
            "Yeah, that's right. She would like this.",
            "Why are they out there? Just get him.",
            "If you think about it, how could they know?",
        ];
        let mut cues = cues_of(&english, 12);
        assert_eq!(eng().clean_cues(&mut cues), 12);
        assert_eq!(cues[0].text, "I know what you did, and I think it's fine.");
        // Too little text to judge: cleaned as asked.
        let mut cues = cues_of(&["Je l'ai vu."], 3);
        assert_eq!(eng().clean_cues(&mut cues), 3);
    }

    #[test]
    fn cleaning_twice_changes_nothing_more() {
        // Seeded mix of the tokens the rules act on, with tags and marks.
        let tokens = [
            "l",
            "|",
            "1",
            "I",
            "lt",
            "lf",
            "ls",
            "d'you",
            "dont",
            "Iike",
            "itis",
            "wont",
            "you",
            "know",
            "made",
            "the",
            "...",
            ". . .",
            ".",
            "!",
            "?",
            ",",
            "-",
            "--",
            "<i>",
            "</i>",
            "{\\an8}",
            "<font color=\"#fff\">",
            "</font>",
            "♪",
            "\"",
            "'",
            "(",
            ")",
            "[",
            "]",
            "Mr.",
            "12",
            "10:30",
            "NO",
            "WAIT",
            "Episode",
            "\n",
            "_..",
            "~",
            "/",
            "£1",
            "I'Il",
            "heIp",
            "Don1look",
            "Ac0ol",
            "AlVIBULANCE",
            "0",
            "ﬁ",
            "ﬂ",
            "ν",
            "Exacﬂy",
            "www.lt.com",
            "C:\\lt",
            "./lt/a.sh",
            "\"C:\\",
            "/lt/",
            "\\",
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let cleaner = eng();
        for _ in 0..4_000 {
            let len = 1 + next(12);
            let mut text = String::new();
            for _ in 0..len {
                if !text.is_empty() && next(3) > 0 {
                    text.push(' ');
                }
                text.push_str(tokens[next(tokens.len())]);
            }
            let once = cleaner.clean_text(&text, None);
            let twice = cleaner.clean_text(&once, None);
            assert_eq!(twice, once, "input {text:?}");
        }
    }

    #[test]
    fn regex_rules_apply() {
        // Upstream eng: \b([Dd])on['’]l\b -> $1on't.
        assert_eq!(eng().clean_text("I don'l know.", None), "I don't know.");
    }

    #[test]
    fn end_line_full_stop_waits_for_a_running_sentence() {
        let rules = eng().rules;
        let Some((from, to)) = rules
            .end_lines
            .iter()
            .find(|(from, to)| to.ends_with('.') && !from.ends_with('.'))
        else {
            return;
        };
        let text = format!("Well{from}");
        let fixed = eng().clean_text(&text, None);
        assert!(fixed.contains(to.trim()), "{fixed}");
        let following = Following {
            gap_ms: 100,
            text: "<i>and then</i>",
        };
        assert_eq!(eng().fix_lines(&text, Some(following)), text);
    }

    #[test]
    fn replace_word_respects_boundaries() {
        assert_eq!(replace_word("l'm fine", "l'm", "I'm"), "I'm fine");
        assert_eq!(replace_word("all'm", "l'm", "I'm"), "all'm");
        assert_eq!(replace_word("(l'm)", "l'm", "I'm"), "(I'm)");
        assert_eq!(replace_word("xab ab", "ab", "cd"), "xab cd");
    }

    #[test]
    fn split_line_matches_subtitle_edit() {
        let parts = split_line("<i>Hi, it's</i> {\\an8}me—");
        let kinds: Vec<_> = parts.iter().map(|p| (p.0, p.1)).collect();
        assert_eq!(
            kinds,
            vec![
                (Part::Tag, "<i>"),
                (Part::Word, "Hi"),
                (Part::Special, ","),
                (Part::Whitespace, " "),
                (Part::Word, "it's"),
                (Part::Tag, "</i>"),
                (Part::Whitespace, " "),
                (Part::Tag, "{\\an8}"),
                (Part::Word, "me"),
                (Part::Special, "—"),
            ]
        );
        assert_eq!(
            split_line("a < b"),
            vec![
                (Part::Word, "a"),
                (Part::Whitespace, " "),
                (Part::Special, "<"),
                (Part::Whitespace, " "),
                (Part::Word, "b")
            ]
        );
    }

    #[test]
    fn strip_affixes_matches_subtitle_edit() {
        assert_eq!(
            strip_affixes("-\"(lt!?"),
            ("lt".into(), "-\"(".into(), "!?".into())
        );
        assert_eq!(
            strip_affixes("."),
            (".".into(), String::new(), String::new())
        );
    }

    #[test]
    fn question_mark_inside_a_word_gets_a_space() {
        // "What?Now" is not a list word, so only the space is added.
        assert_eq!(eng().fix_word("What?Now"), "What? Now");
    }

    #[test]
    fn i_or_1_after_a_lowercase_letter_reads_as_l() {
        for (from, to) in [
            ("heleboeI", "heleboel"),
            ("boeI", "boel"),
            ("teIt", "telt"),
            ("sequeI", "sequel"),
            ("geveI", "gevel"),
            ("he1p", "help"),
            ("heIIo", "hello"),
        ] {
            assert_eq!(i_or_1_in_lowercase_word(from), to);
        }
        for kept in [
            "McIntyre",
            "MacIntosh",
            "MI6",
            "2Ic",
            "a1b2",
            "I",
            "Ifs",
            "be1",
        ] {
            assert_eq!(i_or_1_in_lowercase_word(kept), kept);
        }
    }

    #[test]
    fn zero_next_to_a_lowercase_letter_reads_as_o() {
        for (from, to) in [("g00d", "good"), ("s0on", "soon"), ("Ac0ol", "Acool")] {
            assert_eq!(zero_in_lowercase_word(from), to);
        }
        for kept in ["10am", "20th", "1960s", "0", "0nly", "t0pm", "c0de", "x10"] {
            assert_eq!(zero_in_lowercase_word(kept), kept);
        }
    }

    #[test]
    fn lowercase_l_in_a_capitalised_word_reads_as_i() {
        assert_eq!(lowercase_l_in_uppercase_word("SCARLETTl"), "SCARLETTI");
        assert_eq!(lowercase_l_in_uppercase_word("AlVIBULANCE"), "AIVIBULANCE");
        for kept in ["lll", "Hello", "SCARLETT'l", "<l>LL", "WAIT"] {
            assert_eq!(lowercase_l_in_uppercase_word(kept), kept);
        }
    }

    #[test]
    fn in_word_misreads_reach_the_whole_word_rules() {
        let cleaner = eng();
        assert_eq!(
            cleaner.clean_text("Don1look back.", None),
            "Don't look back."
        );
        assert_eq!(cleaner.clean_text("Ac0ol head.", None), "A cool head.");
        assert_eq!(cleaner.clean_text("AN AlVIBULANCE!", None), "AN AMBULANCE!");
        // Without a rule for the second key the word stays as it was.
        assert_eq!(cleaner.clean_text("Win10 is out.", None), "Win10 is out.");
        assert_eq!(cleaner.clean_text("heIp", None), "heIp");
    }

    #[test]
    fn ligatures_and_a_greek_nu_are_read_as_letters() {
        let cleaner = eng();
        assert_eq!(
            cleaner.clean_text("The ﬁnal oﬀer.", None),
            "The final offer."
        );
        assert_eq!(cleaner.clean_text("A ﬄuﬀy ﬃx", None), "A ffluffy ffix");
        assert_eq!(
            cleaner.clean_text("It's νery good.", None),
            "It's very good."
        );
        // A rule for the ligature spelling wins over its letters.
        assert_eq!(cleaner.clean_text("Exacﬂy.", None), "Exactly.");
    }

    #[test]
    fn addresses_and_paths_are_left_as_they_are() {
        let cleaner = eng();
        for text in [
            "Go to www.lt.com now.",
            "See http://example.com/lt/please",
            "It's in C:\\lt\\file.txt",
            "Open ./lt/run.sh first.",
            "Open \"C:\\My lt\\file.txt\" first.",
        ] {
            assert_eq!(cleaner.clean_text(text, None), text);
        }
        // The text around an address is still cleaned, each side on its own.
        assert_eq!(
            cleaner.clean_text("lt's at www.lt.com, lt is.", None),
            "It's at www.lt.com, It is."
        );
        // A slash on its own is no path.
        assert_eq!(
            cleaner.clean_text("lt is 1/2 done.", None),
            "It is 1/2 done."
        );
    }

    /// Subtitle Edit's `Address` expression as it is written there, with its
    /// look-around, finds what the linear search finds.
    #[test]
    fn a_bare_web_name_is_left_as_it_is() {
        let cleaner = eng();
        // "itis" alone is a rule key; inside a name it is not a word.
        let text = "Visit www.itis.com today.";
        assert_eq!(cleaner.clean_text(text, None), text);
        assert_eq!(cleaner.clean_text("WWW.ITIS.COM", None), "WWW.ITIS.COM");
    }

    #[test]
    fn a_line_break_before_an_address_is_kept() {
        let cleaner = eng();
        for text in [
            "Hello.\nhttps://example.com",
            "Hello.\r\nwww.example.com now",
            "See https://example.com\nGoodbye.",
        ] {
            assert_eq!(cleaner.clean_text(text, None), text);
        }
    }

    #[test]
    fn address_search_matches_subtitle_edits_expression() {
        let upstream = engine::fancy(concat!(
            r#"(?i)["“](?:[a-z]:[/\\]|\\\\|/[\w.-]{3,}/(?=[\w.-][\w./-])|(?:\.{1,2}|~)[/\\])[^"”\r\n]+["”]"#,
            r#"|(?<![\w/\\])(?:[a-z][a-z0-9+.-]*://|www\.|[\w.-]+\.[a-z]{2,}/|[a-z]:[/\\]|\\\\"#,
            r#"|(?:\.{1,2}|~)[/\\]|//(?=\w)|/[\w.-]{3,}/(?=[\w.-][\w./-])|\\(?=[\w'’-]+\.\w+)"#,
            r#"|[\w.-]+[/\\](?=[^\s<>"]*\.\w+))[^\s<>"“”]+"#,
        ))
        .unwrap();
        let alphabet = [
            "a", "b", "c", "w", "x", ".", "/", "\\", ":", "~", "-", "\"", " ", "1", "'", "<",
        ];
        // A fixed linear congruential sequence: the same strings every run.
        let mut state: u64 = 0x5eed;
        for _ in 0..20_000 {
            let mut text = String::new();
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let len = 1 + (state >> 59) as usize;
            for _ in 0..len {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                text.push_str(alphabet[(state >> 60) as usize]);
            }
            let expected: Vec<_> = upstream
                .find_iter(&text)
                .map(|m| m.unwrap().range())
                .collect();
            assert_eq!(addresses(&text), expected, "{text:?}");
        }
    }

    #[test]
    fn address_search_follows_subtitle_edit() {
        let found = |text: &str| -> Vec<String> {
            addresses(text)
                .into_iter()
                .map(|r| text[r].to_string())
                .collect()
        };
        assert_eq!(found("see dir/run.sh now"), ["dir/run.sh"]);
        // A directory needs a file name after it.
        assert!(found("and/or this").is_empty());
        // Nothing that ends a word may stand right before an address.
        assert!(found("x//y").is_empty());
        assert_eq!(found("go //host/x"), ["//host/x"]);
        assert_eq!(found("at http://a.b/c?d=1, then"), ["http://a.b/c?d=1,"]);
        assert_eq!(found(r"open \\srv\share now"), [r"\\srv\share"]);
        assert_eq!(found(r"in \x.txt"), [r"\x.txt"]);
        assert_eq!(
            found(r#"read "C:\My Files\a b.txt" now"#),
            [r#""C:\My Files\a b.txt""#]
        );
        assert_eq!(found("see /usr/lib/x"), ["/usr/lib/x"]);
        assert!(found("He said /I can/").is_empty());
        assert_eq!(found("~/notes.txt"), ["~/notes.txt"]);
        assert!(found(&"a/b ".repeat(2000)).is_empty());
        assert_eq!(found(r#"x"C:\a b""#), [r#""C:\a b""#]);
        assert_eq!(found("ab/cd/e.txt"), ["ab/cd/e.txt"]);
    }

    #[test]
    fn clean_cues_counts_changes_and_uses_the_next_cue() {
        let mut cues = vec![
            Cue {
                start_ms: 0,
                end_ms: 1000,
                text: "lt is.".into(),
            },
            Cue {
                start_ms: 1000,
                end_ms: 2000,
                text: "Fine.".into(),
            },
        ];
        assert_eq!(eng().clean_cues(&mut cues), 1);
        assert_eq!(cues[0].text, "It is.");
    }

    #[test]
    fn oversized_text_is_left_alone() {
        let text = "lt ".repeat(MAX_CUE_CHARS);
        assert_eq!(eng().clean_text(&text, None), text);
    }

    #[test]
    fn hostile_text_never_panics() {
        let samples = [
            "<", "<i", "{\\", "{\\an8", "<i></i>", "\"", "-", "¶", "\r\n\r\n", "é?é", "?", "a?b",
            "\u{feff}", "𝔘?x", "ﬃ", "ν", "/", "\\", "www.", "\"c:\\", "//", "0I1l", "Mac",
        ];
        for (code, _) in RULE_SETS {
            let cleaner = Cleaner::for_language(code).unwrap();
            for a in samples {
                for b in samples {
                    let text = format!("{a}{b} lt {b}{a}");
                    let _ = cleaner.clean_text(&text, Some(Following { gap_ms: 0, text: a }));
                }
            }
        }
    }
}
