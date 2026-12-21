//! A JSON answer read in place: values are slices of the decoded body, walked
//! with `sonic-rs`'s lazy iterators, so no tree is built for the document.
//!
//! [`validate`] accepts and rejects exactly what decoding into a
//! `serde_json::Value` would, with the same error, so a body that reaches the
//! walker has already passed the checks a tree decode applied (nesting limit,
//! number range, string escapes). Scalars are read through `serde_json` so a
//! value reads back exactly as a decoded `Value` did: number formatting,
//! string escapes, and objects keyed the way the plugin's `serde_json` build
//! keys them (insertion order, a repeated key keeping its first position and
//! its last value).

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use sonic_rs::LazyValue;

/// Checks `text` as `serde_json::from_str::<serde_json::Value>` would, without
/// building the value.
pub(crate) fn validate(text: &str) -> Result<(), serde_json::Error> {
    serde_json::from_str::<Checked>(text).map(|_| ())
}

/// One JSON value of a body that passed [`validate`], as its own text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JsonNode<'a>(&'a str);

impl<'a> JsonNode<'a> {
    /// The document's top value. `text` must have passed [`validate`].
    pub(crate) fn root(text: &'a str) -> Self {
        Self(text.trim_matches([' ', '\t', '\n', '\r']))
    }

    fn first_byte(self) -> u8 {
        self.0.as_bytes().first().copied().unwrap_or(b'n')
    }

    pub(crate) fn is_array(self) -> bool {
        self.first_byte() == b'['
    }

    pub(crate) fn is_object(self) -> bool {
        self.first_byte() == b'{'
    }

    /// An array's elements, in order; nothing for any other value.
    pub(crate) fn elements(self) -> impl Iterator<Item = JsonNode<'a>> {
        self.is_array()
            .then(|| sonic_rs::to_array_iter(self.0))
            .into_iter()
            .flatten()
            .map_while(Result::ok)
            .filter_map(|value| borrowed(&value))
    }

    /// An object's members in document order, repeats included.
    fn members(self) -> impl Iterator<Item = (Cow<'a, str>, JsonNode<'a>)> {
        self.is_object()
            .then(|| sonic_rs::to_object_iter(self.0))
            .into_iter()
            .flatten()
            .map_while(Result::ok)
            .filter_map(|(key, value)| Some((key, borrowed(&value)?)))
    }

    /// An object's member values: one per distinct key, at the key's first
    /// position, holding its last value.
    pub(crate) fn object_values(self) -> Vec<JsonNode<'a>> {
        let mut values = Vec::new();
        let mut positions = HashMap::<Cow<'a, str>, usize>::new();
        for (key, value) in self.members() {
            match positions.get(&key) {
                Some(&position) => values[position] = value,
                None => {
                    positions.insert(key, values.len());
                    values.push(value);
                }
            }
        }
        values
    }

    /// An object's member `key` (its last value when repeated); nothing for
    /// any other value.
    pub(crate) fn get(self, key: &str) -> Option<JsonNode<'a>> {
        if !self.is_object() {
            return None;
        }
        if self.0.len() > MEMBER_INDEX_MAX_OBJECT_BYTES {
            return self
                .members()
                .filter(|(name, _)| name == key)
                .last()
                .map(|(_, value)| value);
        }
        MEMBER_INDEX.with_borrow_mut(|entries| {
            // Most recent first: a miss reuses the older entry.
            if entries[0].object != self.0 {
                entries.swap(0, 1);
            }
            let index = &mut entries[0];
            if index.object != self.0 {
                #[cfg(test)]
                MEMBER_INDEX_BUILDS.with(|builds| builds.set(builds.get() + 1));
                index.object.clear();
                index.object.push_str(self.0);
                index.members.clear();
                let base = self.0.as_ptr() as usize;
                index.members.extend(self.members().map(|(name, value)| {
                    let start = (value.0.as_ptr() as usize).saturating_sub(base);
                    (name.into_owned(), start..start + value.0.len())
                }));
                // The index gives memory back once a large row has passed.
                index.object.shrink_to(MEMBER_INDEX_MAX_OBJECT_BYTES / 16);
                index.members.shrink_to(64);
            }
            index
                .members
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .and_then(|(_, range)| self.0.get(range.clone()))
                .map(JsonNode)
        })
    }

    /// An array's element at `index`; nothing for any other value.
    pub(crate) fn index(self, index: usize) -> Option<JsonNode<'a>> {
        self.elements().nth(index)
    }

    /// The value as text: a string's contents, an empty string for `null`,
    /// a number or boolean as written by `serde_json`, an array's elements
    /// joined with `,`, and an object as compact JSON.
    pub(crate) fn text(self) -> String {
        match self.first_byte() {
            b'n' => String::new(),
            b'"' => self.string(),
            b'[' => self
                .elements()
                .map(JsonNode::text)
                .collect::<Vec<_>>()
                .join(","),
            b't' | b'f' => self.0.to_string(),
            b'{' => self.compact(),
            _ => serde_json::from_str::<serde_json::Number>(self.0)
                .map(|number| number.to_string())
                .unwrap_or_else(|_| self.0.to_string()),
        }
    }

    /// A string's contents, anything else as compact JSON.
    pub(crate) fn string_or_compact(self) -> String {
        if self.first_byte() == b'"' {
            self.string()
        } else {
            self.compact()
        }
    }

    fn string(self) -> String {
        serde_json::from_str::<String>(self.0).unwrap_or_default()
    }

    /// The value written back as compact JSON by `serde_json`.
    pub(crate) fn compact(self) -> String {
        serde_json::from_str::<serde_json::Value>(self.0)
            .map(|value| value.to_string())
            .unwrap_or_else(|_| self.0.to_string())
    }
}

/// Objects up to this size have their members indexed once for repeated
/// lookups; a larger one is scanned on every lookup instead of copied.
const MEMBER_INDEX_MAX_OBJECT_BYTES: usize = 64 * 1024;

/// The members of one object, keyed by the object's text, so equal text gives
/// equal members wherever it lives.
#[derive(Default)]
struct MemberIndex {
    object: String,
    members: Vec<(String, std::ops::Range<usize>)>,
}

thread_local! {
    /// The two objects looked up last. A search reads every field of one row
    /// before moving on, and a selector such as `attributes.name` looks in the
    /// row and then in its child, so both stay indexed for the whole row.
    static MEMBER_INDEX: std::cell::RefCell<[MemberIndex; 2]> = std::cell::RefCell::default();
}

#[cfg(test)]
thread_local! {
    /// How many objects this thread has indexed.
    static MEMBER_INDEX_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The value's text as a slice of the body; a body passed as `&str` is always
/// borrowed.
fn borrowed<'a>(value: &LazyValue<'a>) -> Option<JsonNode<'a>> {
    match value.as_raw_cow() {
        Cow::Borrowed(raw) => Some(JsonNode(raw)),
        Cow::Owned(_) => None,
    }
}

/// Walks a value the way `serde_json::Value` decodes one and keeps nothing.
struct Checked;

impl<'de> Deserialize<'de> for Checked {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(CheckedVisitor)
    }
}

struct CheckedVisitor;

impl<'de> Visitor<'de> for CheckedVisitor {
    type Value = Checked;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Checked, E> {
        Ok(Checked)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Checked, E> {
        Ok(Checked)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Checked, E> {
        Ok(Checked)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Checked, E> {
        Ok(Checked)
    }

    fn visit_str<E>(self, _: &str) -> Result<Checked, E> {
        Ok(Checked)
    }

    fn visit_unit<E>(self) -> Result<Checked, E> {
        Ok(Checked)
    }

    fn visit_none<E>(self) -> Result<Checked, E> {
        Ok(Checked)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Checked, D::Error> {
        Checked::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Checked, A::Error> {
        while seq.next_element::<Checked>()?.is_some() {}
        Ok(Checked)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Checked, A::Error> {
        while map.next_key::<Checked>()?.is_some() {
            map.next_value::<Checked>()?;
        }
        Ok(Checked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(text: &str) -> String {
        validate(text).unwrap_err().to_string()
    }

    /// Acceptance and errors are those of a `serde_json::Value` decode.
    #[test]
    fn validation_accepts_and_rejects_as_a_value_decode_did() {
        let nested = |depth: usize| format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        validate(&nested(127)).unwrap();
        assert_eq!(
            error(&nested(128)),
            "recursion limit exceeded at line 1 column 128"
        );
        let nested_objects = format!("{}1{}", r#"{"a":"#.repeat(128), "}".repeat(128));
        assert_eq!(
            error(&nested_objects),
            "recursion limit exceeded at line 1 column 636"
        );
        assert_eq!(
            error(r#"["\ud800"]"#),
            "unexpected end of hex escape at line 1 column 9"
        );
        assert_eq!(
            error(r#"["\udc00"]"#),
            "lone leading surrogate in hex escape at line 1 column 8"
        );
        assert_eq!(
            error(r#"{"\udc00":1}"#),
            "lone leading surrogate in hex escape at line 1 column 8"
        );
        validate(r#"["\ud83d\ude00"]"#).unwrap();
        assert_eq!(error("[1] x"), "trailing characters at line 1 column 5");
        validate("  [1]   ").unwrap();
        assert_eq!(
            error("[\"a\u{1}\"]"),
            "control character (\\u0000-\\u001F) found while parsing a string at line 1 column 4"
        );
        assert_eq!(error(r#"{"a":1,}"#), "trailing comma at line 1 column 8");
        assert_eq!(error("[1,]"), "trailing comma at line 1 column 4");
        assert_eq!(error("{1:2}"), "key must be a string at line 1 column 2");
        assert_eq!(error("[01]"), "invalid number at line 1 column 3");
        assert_eq!(error("[1e400]"), "number out of range at line 1 column 6");
        assert_eq!(error("[NaN]"), "expected value at line 1 column 2");
        assert_eq!(error(""), "EOF while parsing a value at line 1 column 0");
        assert_eq!(error("[1"), "EOF while parsing a list at line 1 column 2");
        assert_eq!(error(r#"{"a" 1}"#), "expected `:` at line 1 column 6");
    }

    #[test]
    fn numbers_read_as_serde_json_writes_them() {
        let text = "[0, -7, 1.0, 1.5, 1e2, 1E-7, -0, 0.1, 123456789.123456789, \
                    18446744073709551615, 18446744073709551616, -9223372036854775808, \
                    100000000000000000000000000000, 2.5e-3, 1.7976931348623157e308]";
        validate(text).unwrap();
        let values = JsonNode::root(text)
            .elements()
            .map(JsonNode::text)
            .collect::<Vec<_>>();
        assert_eq!(
            values,
            [
                "0",
                "-7",
                "1.0",
                "1.5",
                "100.0",
                "1e-7",
                "-0.0",
                "0.1",
                "123456789.12345679",
                "18446744073709551615",
                "1.8446744073709552e+19",
                "-9223372036854775808",
                "1e+29",
                "0.0025",
                "1.7976931348623157e+308",
            ]
        );
    }

    #[test]
    fn scalars_strings_and_containers_read_as_before() {
        let text = r#" {"null": null, "yes": true, "no": false,
            "escaped": "a\"b\\c\/d\n\t\u00e9\ud83d\ude00 \u2028",
            "plain": "😀 é",
            "list": [1, "two", null, [3, 4], {"k": "v"}],
            "object": {"b": 1, "a": [true, null], "s": "x\u0001"},
            "empty": "", "emptylist": [], "emptyobject": {} } "#;
        validate(text).unwrap();
        let root = JsonNode::root(text);
        let text_of = |key: &str| root.get(key).map(JsonNode::text);
        assert_eq!(text_of("null").as_deref(), Some(""));
        assert_eq!(text_of("yes").as_deref(), Some("true"));
        assert_eq!(text_of("no").as_deref(), Some("false"));
        assert_eq!(
            text_of("escaped").as_deref(),
            Some("a\"b\\c/d\n\té😀 \u{2028}")
        );
        assert_eq!(text_of("plain").as_deref(), Some("😀 é"));
        assert_eq!(text_of("list").as_deref(), Some(r#"1,two,,3,4,{"k":"v"}"#));
        assert_eq!(
            text_of("object").as_deref(),
            Some(r#"{"b":1,"a":[true,null],"s":"x\u0001"}"#)
        );
        assert_eq!(text_of("empty").as_deref(), Some(""));
        assert_eq!(text_of("emptylist").as_deref(), Some(""));
        assert_eq!(text_of("emptyobject").as_deref(), Some("{}"));
        assert_eq!(text_of("missing"), None);
        assert_eq!(
            root.get("escaped").map(JsonNode::compact).as_deref(),
            Some("\"a\\\"b\\\\c/d\\n\\té😀 \u{2028}\"")
        );
        assert_eq!(
            root.get("list").map(JsonNode::string_or_compact).as_deref(),
            Some(r#"[1,"two",null,[3,4],{"k":"v"}]"#)
        );
        assert_eq!(
            root.get("plain")
                .map(JsonNode::string_or_compact)
                .as_deref(),
            Some("😀 é")
        );
    }

    /// A repeated key keeps its first position and its last value, the way
    /// the plugin's `serde_json` (built with `preserve_order`) decoded it.
    #[test]
    fn repeated_keys_keep_the_first_position_and_the_last_value() {
        let text = r#"{"b": 1, "a": 2, "b": 3, "c": {"x": 1, "x": 2}, "\u0061": 4}"#;
        validate(text).unwrap();
        let root = JsonNode::root(text);
        assert_eq!(root.get("b").map(JsonNode::text).as_deref(), Some("3"));
        assert_eq!(root.get("a").map(JsonNode::text).as_deref(), Some("4"));
        assert_eq!(
            root.object_values()
                .into_iter()
                .map(JsonNode::text)
                .collect::<Vec<_>>(),
            ["3", "4", r#"{"x":2}"#]
        );
        assert_eq!(root.compact(), r#"{"b":3,"a":4,"c":{"x":2}}"#);
    }

    #[test]
    fn keys_and_indexes_reach_only_their_own_kind() {
        let text = r#"{"0": "key", "list": ["first", "second"]}"#;
        validate(text).unwrap();
        let root = JsonNode::root(text);
        assert_eq!(root.index(0), None);
        assert_eq!(root.get("0").map(JsonNode::text).as_deref(), Some("key"));
        let list = root.get("list").unwrap();
        assert_eq!(list.get("0"), None);
        assert_eq!(list.index(1).map(JsonNode::text).as_deref(), Some("second"));
        assert_eq!(list.index(2), None);
        assert!(list.object_values().is_empty());
        assert_eq!(root.elements().count(), 0);
    }

    /// Lookups switch between objects of equal length, return to an earlier
    /// one, and read an object too large to index, each from its own text.
    #[test]
    fn lookups_read_each_object_from_its_own_text() {
        let text = format!(
            r#"[{{"k": "aa", "k": "ab"}}, {{"k": "ba", "j": 1}}, {{"k": "aa", "k": "ab"}}, {{"pad": "{}", "k": "big"}}]"#,
            "x".repeat(MEMBER_INDEX_MAX_OBJECT_BYTES)
        );
        validate(&text).unwrap();
        let rows = JsonNode::root(&text).elements().collect::<Vec<_>>();
        let read = |row: JsonNode<'_>| row.get("k").map(JsonNode::text);
        assert_eq!(read(rows[0]).as_deref(), Some("ab"));
        assert_eq!(read(rows[1]).as_deref(), Some("ba"));
        assert_eq!(rows[1].get("j").map(JsonNode::text).as_deref(), Some("1"));
        assert_eq!(rows[0].get("j"), None);
        assert_eq!(read(rows[2]).as_deref(), Some("ab"));
        assert_eq!(read(rows[3]).as_deref(), Some("big"));
        assert_eq!(read(rows[1]).as_deref(), Some("ba"));
    }

    /// A row and its child are each indexed once, however many fields are read
    /// through them.
    #[test]
    fn nested_lookups_index_each_object_once() {
        let text = r#"[{"id": 1, "attributes": {"name": "a", "size": 10, "seeders": 3}},
            {"id": 2, "attributes": {"name": "b", "size": 20, "seeders": 4}},
            {"id": 3, "attributes": {"name": "c", "size": 30, "seeders": 5}}]"#;
        validate(text).unwrap();
        let before = MEMBER_INDEX_BUILDS.get();
        let mut read = Vec::new();
        for row in JsonNode::root(text).elements() {
            for key in ["name", "size", "seeders", "name"] {
                let value = row.get("attributes").and_then(|child| child.get(key));
                read.push(value.map(JsonNode::text).unwrap());
            }
            read.push(row.get("id").map(JsonNode::text).unwrap());
        }
        assert_eq!(
            read,
            [
                "a", "10", "3", "a", "1", "b", "20", "4", "b", "2", "c", "30", "5", "c", "3"
            ]
        );
        // Three rows, each with one child.
        assert_eq!(MEMBER_INDEX_BUILDS.get() - before, 6);
    }

    /// The deepest document a decode accepts is walked to the bottom.
    #[test]
    fn the_deepest_accepted_document_is_walked() {
        let text = format!("{}\"deep\"{}", r#"{"a":"#.repeat(127), "}".repeat(127));
        validate(&text).unwrap();
        let mut node = JsonNode::root(&text);
        for _ in 0..127 {
            node = node.get("a").unwrap();
        }
        assert_eq!(node.text(), "deep");
    }
}
