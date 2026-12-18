//! Reading Subtitle Edit `*_OCRFixReplaceList.xml` files and layering the
//! repository's overlay files on them.
//!
//! This module runs in `build.rs`, which turns the result into static tables;
//! the library never parses XML at run time. It is also compiled into the
//! library's tests so the overlay rules are tested directly.

use std::collections::HashSet;

/// The rule groups the cleanup engine applies, in Subtitle Edit's section
/// names. `PartialWords` and `RegularExpressionsIfSpelledCorrectly` only feed
/// Subtitle Edit's spell-check guesses, so they are not read.
pub const GROUPS: [&str; 8] = [
    "WholeWords",
    "PartialWordsAlways",
    "WholeLines",
    "PartialLinesAlways",
    "PartialLines",
    "BeginLines",
    "EndLines",
    "RegularExpressions",
];

/// Sections that may appear in an upstream list and are not used.
const IGNORED: [&str; 4] = [
    "PartialWords",
    "RegularExpressionsIfSpelledCorrectly",
    "RemovedRegularExpressions",
    "RemovedRegularExpressionsIfSpelledCorrectly",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub from: String,
    pub to: String,
}

/// One language's rules: for each of [`GROUPS`], its entries in file order,
/// each key once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lists {
    pub groups: [Vec<Entry>; GROUPS.len()],
}

fn group_index(name: &str) -> Option<usize> {
    GROUPS.iter().position(|g| *g == name)
}

fn is_regex_group(index: usize) -> bool {
    GROUPS[index] == "RegularExpressions"
}

fn attributes<'a>(
    node: roxmltree::Node<'a, 'a>,
    regex: bool,
) -> (Option<&'a str>, Option<&'a str>) {
    if regex {
        (node.attribute("find"), node.attribute("replaceWith"))
    } else {
        (node.attribute("from"), node.attribute("to"))
    }
}

fn document(xml: &str) -> Result<roxmltree::Document<'_>, String> {
    roxmltree::Document::parse(xml.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())
}

impl Lists {
    /// Read an upstream list the way Subtitle Edit loads it: every section of a
    /// name is read (some files repeat a section), the first entry for a key
    /// wins, and an entry whose `from` equals its `to`, or whose regex `find` is
    /// empty, is skipped.
    pub fn parse_upstream(xml: &str) -> Result<Lists, String> {
        let doc = document(xml)?;
        let mut lists = Lists::default();
        let mut seen: [HashSet<String>; GROUPS.len()] = Default::default();
        for section in doc.root_element().children().filter(|n| n.is_element()) {
            let name = section.tag_name().name();
            let Some(index) = group_index(name) else {
                if IGNORED.contains(&name) {
                    continue;
                }
                return Err(format!("unknown section <{name}>"));
            };
            let regex = is_regex_group(index);
            for item in section.children().filter(|n| n.is_element()) {
                let (Some(from), Some(to)) = attributes(item, regex) else {
                    continue;
                };
                if from.is_empty() || (!regex && from == to) {
                    continue;
                }
                if seen[index].insert(from.to_string()) {
                    lists.groups[index].push(Entry {
                        from: from.to_string(),
                        to: to.to_string(),
                    });
                }
            }
        }
        Ok(lists)
    }

    /// Add `other`'s entries for keys this list does not have yet, after its
    /// own (two upstream files for one language: the first wins).
    pub fn merge_first_wins(&mut self, other: Lists) {
        for (index, entries) in other.groups.into_iter().enumerate() {
            let have: HashSet<String> = self.groups[index].iter().map(|e| e.from.clone()).collect();
            self.groups[index].extend(entries.into_iter().filter(|e| !have.contains(&e.from)));
        }
    }

    /// Layer an overlay file on these lists.
    ///
    /// An overlay uses the same sections and attributes as an upstream list.
    /// In each section, an entry:
    ///
    /// * whose key is not upstream is added after the upstream entries;
    /// * whose key is upstream replaces that entry's value in place, keeping
    ///   its position in the order;
    /// * with `disabled="true"` switches the upstream entry with that key off.
    ///
    /// An overlay that disables a key that is not there, replaces a value with
    /// the same value, repeats a key, or names an unknown section is an error,
    /// so an overlay cannot drift silently when the upstream lists move.
    ///
    /// Returns the regular expressions the overlay added or changed, which the
    /// build requires to compile.
    pub fn apply_overlay(&mut self, xml: &str) -> Result<Vec<String>, String> {
        let doc = document(xml)?;
        let mut regexes = Vec::new();
        for section in doc.root_element().children().filter(|n| n.is_element()) {
            let name = section.tag_name().name();
            let index =
                group_index(name).ok_or_else(|| format!("overlay: unknown section <{name}>"))?;
            let regex = is_regex_group(index);
            let mut keys = HashSet::new();
            for item in section.children().filter(|n| n.is_element()) {
                let (from, to) = attributes(item, regex);
                let from = from.filter(|f| !f.is_empty()).ok_or_else(|| {
                    format!(
                        "overlay <{name}>: an entry has no {}",
                        if regex { "find" } else { "from" }
                    )
                })?;
                if !keys.insert(from.to_string()) {
                    return Err(format!("overlay <{name}>: {from:?} appears twice"));
                }
                let entries = &mut self.groups[index];
                let existing = entries.iter().position(|e| e.from == from);
                match item.attribute("disabled") {
                    Some("true") => {
                        if to.is_some() {
                            return Err(format!(
                                "overlay <{name}>: disabled {from:?} has a replacement"
                            ));
                        }
                        let at = existing.ok_or_else(|| {
                            format!("overlay <{name}>: disables {from:?}, which is not upstream")
                        })?;
                        entries.remove(at);
                    }
                    Some(other) => {
                        return Err(format!("overlay <{name}>: disabled={other:?} on {from:?}"));
                    }
                    None => {
                        let to = to.ok_or_else(|| {
                            format!("overlay <{name}>: {from:?} has no replacement")
                        })?;
                        if !regex && from == to {
                            return Err(format!("overlay <{name}>: {from:?} replaces itself"));
                        }
                        if regex {
                            regexes.push(from.to_string());
                        }
                        match existing {
                            Some(at) if entries[at].to == to => {
                                return Err(format!(
                                    "overlay <{name}>: {from:?} -> {to:?} is already upstream"
                                ));
                            }
                            Some(at) => entries[at].to = to.to_string(),
                            None => entries.push(Entry {
                                from: from.to_string(),
                                to: to.to_string(),
                            }),
                        }
                    }
                }
            }
        }
        Ok(regexes)
    }

    pub fn group(&self, name: &str) -> &[Entry] {
        &self.groups[group_index(name).expect("known group")]
    }
}

/// Turn a .NET regex replacement into the `regex` crate's syntax: a literal
/// `\n` is a line break (as Subtitle Edit reads it), `$N` and `$&` become
/// `${N}` and `${0}` so a following letter cannot extend the group name, and
/// a `$` that does not start a reference is a literal `$`.
pub fn dotnet_replacement(replacement: &str) -> String {
    let replacement = replacement.replace("\\n", "\n");
    let chars: Vec<char> = replacement.chars().collect();
    let mut out = String::with_capacity(replacement.len() + 8);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c != '$' {
            out.push(c);
            i += 1;
            continue;
        }
        match chars.get(i + 1) {
            Some('$') => {
                out.push_str("$$");
                i += 2;
            }
            Some('&') => {
                out.push_str("${0}");
                i += 2;
            }
            Some(d) if d.is_ascii_digit() => {
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                out.push_str("${");
                out.extend(&chars[i + 1..j]);
                out.push('}');
                i = j;
            }
            Some('{') => match chars[i + 1..].iter().position(|&c| c == '}') {
                Some(close) => {
                    out.extend(&chars[i..i + 2 + close]);
                    i += 2 + close;
                }
                None => {
                    out.push_str("$$");
                    i += 1;
                }
            },
            _ => {
                out.push_str("$$");
                i += 1;
            }
        }
    }
    out
}

/// The first run of at least two literal characters every match of `pattern`
/// must contain, or `None`. A port of Subtitle Edit's
/// `OcrFixReplaceList2.GetRequiredLiteral`: only top-level characters count,
/// nothing inside a group, no character followed by `?`, `*` or `{`, and no
/// pattern with a top-level `|`, inline options or class subtraction.
pub fn required_literal(pattern: &str) -> Option<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut best: Option<String> = None;
    let mut run = String::new();
    let mut depth = 0i32;
    let end_run = |run: &mut String, best: &mut Option<String>| {
        if best.is_none() && run.chars().count() >= 2 {
            *best = Some(run.clone());
        }
        run.clear();
    };
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            let next = *chars.get(i + 1)?;
            if depth == 0 {
                end_run(&mut run, &mut best);
                if next.is_alphanumeric() && !"bBAzZGsSdDwWntrfve".contains(next) {
                    return None;
                }
            }
            i += 2;
            continue;
        }
        if c == '[' {
            let mut j = i + 1;
            if chars.get(j) == Some(&'^') {
                j += 1;
            }
            if chars.get(j) == Some(&']') {
                j += 1;
            }
            while j < chars.len() && chars[j] != ']' {
                if chars[j] == '\\' {
                    j += 1;
                } else if chars[j] == '[' {
                    return None;
                }
                j += 1;
            }
            if j >= chars.len() {
                return None;
            }
            if depth == 0 {
                end_run(&mut run, &mut best);
            }
            i = j + 1;
            continue;
        }
        if c == '(' {
            if depth == 0 {
                end_run(&mut run, &mut best);
            }
            if chars.get(i + 1) == Some(&'?')
                && chars.get(i + 2).is_some_and(|c| "imnsx-".contains(*c))
            {
                return None;
            }
            depth += 1;
            i += 1;
            continue;
        }
        if c == ')' {
            depth -= 1;
            if depth < 0 {
                return None;
            }
            i += 1;
            continue;
        }
        if depth > 0 {
            i += 1;
            continue;
        }
        match c {
            '|' | '{' => return None,
            '?' | '*' => {
                run.pop();
                end_run(&mut run, &mut best);
            }
            '+' | '.' | '^' | '$' | ']' | '}' => end_run(&mut run, &mut best),
            _ => run.push(c),
        }
        i += 1;
    }
    if depth != 0 {
        return None;
    }
    end_run(&mut run, &mut best);
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    const UPSTREAM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<OCRFixReplaceList>
  <WholeWords />
  <WholeWords>
    <Word from="lt" to="It" />
    <Word from="lt" to="ignored, first wins" />
    <Word from="same" to="same" />
    <Word from="Ieft" to="left" />
  </WholeWords>
  <PartialLines>
    <LinePart from="l'm" to="I'm" />
  </PartialLines>
  <RegularExpressions>
    <RegEx find="\bl\b" replaceWith="I" />
  </RegularExpressions>
  <PartialWords><WordPart from="x" to="y" /></PartialWords>
</OCRFixReplaceList>"#;

    fn upstream() -> Lists {
        Lists::parse_upstream(UPSTREAM).unwrap()
    }

    fn pairs(entries: &[Entry]) -> Vec<(&str, &str)> {
        entries
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect()
    }

    #[test]
    fn upstream_reads_repeated_sections_first_wins_and_skips_no_ops() {
        let lists = upstream();
        assert_eq!(
            pairs(lists.group("WholeWords")),
            vec![("lt", "It"), ("Ieft", "left")]
        );
        assert_eq!(
            pairs(lists.group("RegularExpressions")),
            vec![("\\bl\\b", "I")]
        );
    }

    #[test]
    fn overlay_adds_a_rule_after_the_upstream_ones() {
        let mut lists = upstream();
        lists
            .apply_overlay(r#"<OCRFixReplaceList><WholeWords><Word from="wlth" to="with" /></WholeWords></OCRFixReplaceList>"#)
            .unwrap();
        assert_eq!(
            pairs(lists.group("WholeWords")),
            vec![("lt", "It"), ("Ieft", "left"), ("wlth", "with")]
        );
        // A section upstream lacks entirely can be added to as well.
        lists
            .apply_overlay(r#"<OCRFixReplaceList><PartialLinesAlways><LinePart from="|" to="I" /></PartialLinesAlways></OCRFixReplaceList>"#)
            .unwrap();
        assert_eq!(pairs(lists.group("PartialLinesAlways")), vec![("|", "I")]);
    }

    #[test]
    fn overlay_replaces_a_rule_in_place() {
        let mut lists = upstream();
        lists
            .apply_overlay(r#"<OCRFixReplaceList><WholeWords><Word from="lt" to="IT" /></WholeWords></OCRFixReplaceList>"#)
            .unwrap();
        assert_eq!(
            pairs(lists.group("WholeWords")),
            vec![("lt", "IT"), ("Ieft", "left")]
        );
    }

    #[test]
    fn overlay_switches_an_upstream_rule_off() {
        let mut lists = upstream();
        lists
            .apply_overlay(r#"<OCRFixReplaceList><RegularExpressions><RegEx find="\bl\b" disabled="true" /></RegularExpressions></OCRFixReplaceList>"#)
            .unwrap();
        assert!(lists.group("RegularExpressions").is_empty());
    }

    #[test]
    fn overlay_mistakes_are_errors() {
        for overlay in [
            r#"<L><WholeWords><Word from="nope" disabled="true" /></WholeWords></L>"#,
            r#"<L><WholeWords><Word from="lt" to="It" /></WholeWords></L>"#,
            r#"<L><WholeWords><Word from="a" to="a" /></WholeWords></L>"#,
            r#"<L><WholeWords><Word from="a" to="b" /><Word from="a" to="c" /></WholeWords></L>"#,
            r#"<L><WholeWords><Word from="lt" to="x" disabled="true" /></WholeWords></L>"#,
            r#"<L><WholeWords><Word from="lt" disabled="yes" /></WholeWords></L>"#,
            r#"<L><Spelling><Word from="a" to="b" /></Spelling></L>"#,
            r#"<L><PartialWords><WordPart from="a" to="b" /></PartialWords></L>"#,
        ] {
            assert!(upstream().apply_overlay(overlay).is_err(), "{overlay}");
        }
    }

    #[test]
    fn a_second_upstream_file_only_adds_missing_keys() {
        let mut lists = upstream();
        let other = Lists::parse_upstream(
            r#"<L><WholeWords><Word from="lt" to="LT" /><Word from="0n" to="on" /></WholeWords></L>"#,
        )
        .unwrap();
        lists.merge_first_wins(other);
        assert_eq!(
            pairs(lists.group("WholeWords")),
            vec![("lt", "It"), ("Ieft", "left"), ("0n", "on")]
        );
    }

    #[test]
    fn replacements_use_rust_group_syntax() {
        assert_eq!(dotnet_replacement("$1a"), "${1}a");
        assert_eq!(dotnet_replacement("$12 $&"), "${12} ${0}");
        assert_eq!(dotnet_replacement("${name}x"), "${name}x");
        assert_eq!(dotnet_replacement("US$ 5"), "US$$ 5");
        assert_eq!(dotnet_replacement("$$"), "$$");
        assert_eq!(dotnet_replacement("a\\nb"), "a\nb");
    }

    #[test]
    fn required_literal_matches_subtitle_edit() {
        assert_eq!(required_literal(r"\bIl\b").as_deref(), Some("Il"));
        assert_eq!(required_literal(r"(a|b)cd").as_deref(), Some("cd"));
        assert_eq!(required_literal(r"abc?d").as_deref(), Some("ab"));
        assert_eq!(required_literal(r"a|bc"), None);
        assert_eq!(required_literal(r"(?i)abc"), None);
        assert_eq!(required_literal(r"\p{Lu}xy").as_deref(), None);
        assert_eq!(required_literal(r"[a-z]xy").as_deref(), Some("xy"));
        assert_eq!(required_literal(r"x"), None);
    }
}
