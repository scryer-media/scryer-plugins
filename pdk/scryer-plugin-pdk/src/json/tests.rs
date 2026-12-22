use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::*;

#[derive(Debug, Deserialize, PartialEq)]
struct Row<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    size: Option<u64>,
    ratio: Option<f64>,
}

fn nested(levels: usize) -> String {
    format!("{}1{}", "[".repeat(levels), "]".repeat(levels))
}

#[test]
fn typed_decode_borrows_plain_strings_and_owns_escaped_ones() {
    let rows: Vec<Row<'_>> =
        from_slice(br#"[{"name":"plain","size":7},{"name":"tab\there","ratio":0.5,"extra":[1]}]"#)
            .unwrap();
    assert!(matches!(rows[0].name, Cow::Borrowed("plain")));
    assert_eq!(rows[0].size, Some(7));
    assert_eq!(rows[1].name, "tab\there");
    assert_eq!(rows[1].ratio, Some(0.5));
    assert_eq!(rows[1].size, None);
}

#[test]
fn errors_carry_a_kind() {
    let kind = |input: &[u8]| from_slice::<Vec<u64>>(input).unwrap_err().kind();
    assert_eq!(kind(b"[1,"), JsonErrorKind::UnexpectedEnd);
    assert_eq!(kind(b"[1 2]"), JsonErrorKind::Syntax);
    assert_eq!(kind(b"[1] x"), JsonErrorKind::Syntax);
    assert_eq!(kind(b"[\"a\"]"), JsonErrorKind::Data);
    assert_eq!(kind(b"{}"), JsonErrorKind::Data);
    let too_large = from_slice_bounded::<Vec<u64>>(
        b"[1,2,3]",
        Limits {
            max_bytes: 6,
            max_depth: 4,
        },
    )
    .unwrap_err();
    assert_eq!(too_large.kind(), JsonErrorKind::TooLarge);
    assert_eq!((too_large.actual(), too_large.limit()), (Some(7), Some(6)));
}

/// 127 levels decode as they did with `serde_json`; 128 are refused.
#[test]
fn depth_matches_what_serde_json_accepted() {
    let accepted: serde_json::Value = from_str(&nested(127)).unwrap();
    assert!(accepted.is_array());
    let refused = from_str::<serde_json::Value>(&nested(128)).unwrap_err();
    assert_eq!(refused.kind(), JsonErrorKind::TooDeep);
    assert_eq!(refused.limit(), Some(127));
    let tight = from_str_bounded::<Vec<Vec<Vec<u8>>>>(
        &nested(3),
        Limits {
            max_bytes: 1024,
            max_depth: 2,
        },
    )
    .unwrap_err();
    assert_eq!(tight.kind(), JsonErrorKind::TooDeep);
    assert_eq!(
        tight.to_string(),
        "JSON nests deeper than the limit (limit 2 levels) at line 1 column 4"
    );
}

/// Nesting inside a field the target skips is skipped without recursion,
/// as `serde_json` skipped it.
#[test]
fn deep_nesting_in_a_skipped_field_is_skipped() {
    #[derive(Debug, Deserialize)]
    struct Only {
        keep: u8,
    }
    let deeper = format!(r#"{{"skip":{},"keep":4}}"#, nested(10_000));
    assert_eq!(from_str::<Only>(&deeper).unwrap().keep, 4);
}

/// Error text names the cause and position, without input excerpts.
#[test]
fn error_text_is_one_line() {
    #[derive(Debug, Deserialize)]
    struct Only {
        #[allow(dead_code)]
        keep: u8,
    }
    let text = |input: &str| from_str::<Only>(input).unwrap_err().to_string();
    assert_eq!(
        text("<html>"),
        "invalid JSON syntax at line 1 column 1: Invalid JSON value"
    );
    assert_eq!(
        text(r#"{"keep":"x"}"#),
        "JSON does not match the expected shape at line 1 column 11: invalid type: string, expected u8"
    );
    assert_eq!(
        text(r#"{"keep":"#),
        "JSON input ended early at line 1 column 8: EOF while parsing"
    );
}

/// Whatever fails, no form of the error repeats a value beside the fault.
#[test]
fn errors_never_repeat_the_input() {
    use std::error::Error as _;
    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    enum Mode {
        Fast,
    }
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Login {
        token: String,
        #[serde(default)]
        count: u8,
        #[serde(default)]
        mode: Option<Mode>,
        #[serde(default)]
        pair: Option<(u8, u8)>,
        #[serde(default, deserialize_with = "refuses")]
        custom: u8,
    }
    fn refuses<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
        let value = String::deserialize(deserializer)?;
        Err(serde::de::Error::custom(format!("cannot read {value}")))
    }
    let cases = [
        // Beside the fault.
        (r#"{"token":"SECRET" x}"#, "invalid JSON syntax"),
        (r#"{"token":"SECRET","count":}"#, "invalid JSON syntax"),
        (r#"{"token":"SECRET"} SECRET"#, "invalid JSON syntax"),
        (r#"{"token":"SECRET"#, "JSON input ended early"),
        // In the refused value itself.
        (
            r#"{"token":"t","count":"SECRET\", expected SECRET at line 1"}"#,
            "invalid type: string, expected u8",
        ),
        (
            r#"["SECRET", "SECRET"]"#,
            "invalid type: string, expected u8",
        ),
        (
            r#"{"count":300,"token":"SECRET"}"#,
            "invalid value: integer, expected u8",
        ),
        (
            r#"{"token":"SECRET","count":true}"#,
            "invalid type: boolean, expected u8",
        ),
        (
            r#"{"token":"SECRET","pair":[1]}"#,
            "invalid length, expected a tuple of size 2",
        ),
        (r#"{"mode":"SECRET, expected SECRET"}"#, "unknown variant"),
        (r#"{"SECRET, expected SECRET":1}"#, "unknown field"),
        (
            r#"{"token":"SECRET","token":"SECRET"}"#,
            "duplicate field `token`",
        ),
        (r#"{"count":1}"#, "missing field `token`"),
        (
            r#"{"custom":"SECRET"}"#,
            "JSON does not match the expected shape",
        ),
    ];
    for (input, says) in cases {
        for (parser, error) in [
            ("sonic-rs", from_str::<Login>(input).unwrap_err()),
            (
                "serde_json",
                crate::json::legacy::from_str::<Login>(input).unwrap_err(),
            ),
        ] {
            assert!(error.source().is_none());
            let display = error.to_string();
            assert!(display.contains(says), "{parser}: {input}: {display}");
            for text in [
                display,
                format!("{error:#}"),
                format!("{error:?}"),
                format!("{error:#?}"),
            ] {
                assert!(!text.contains("SECRET"), "{parser}: {input}: {text}");
            }
        }
    }
}

/// A stray byte in a skipped field is ignored; one in a decoded string is
/// replaced.
#[test]
fn a_stray_byte_costs_only_its_own_character() {
    #[derive(Debug, Deserialize)]
    struct Only {
        keep: String,
    }
    let skipped = b"{\"skip\":\"caf\xe9\",\"keep\":\"ok\"}";
    assert_eq!(from_slice::<Only>(skipped).unwrap().keep, "ok");
    let decoded = b"{\"keep\":\"caf\xe9\"}";
    assert_eq!(from_slice::<Only>(decoded).unwrap().keep, "caf\u{fffd}");
    assert_eq!(
        from_slice::<Only>(b"{\"keep\":\"caf\xe9\"")
            .unwrap_err()
            .kind(),
        JsonErrorKind::UnexpectedEnd
    );
    for (refused, kind) in [
        (&b"{\"keep\":\"caf\xe9\" x}"[..], JsonErrorKind::Syntax),
        (b"{\"keep\":\"caf\xe9\"} x", JsonErrorKind::Syntax),
        (b"{\"keep\":\xe9}", JsonErrorKind::Syntax),
        (b"{\"skip\":\"caf\xe9\",\"keep\":7}", JsonErrorKind::Data),
        (b"{\"skip\":\"caf\xe9\"}", JsonErrorKind::Data),
    ] {
        let error = from_slice::<Only>(refused).unwrap_err();
        assert_eq!(error.kind(), kind, "{}", refused.escape_ascii());
    }

    #[derive(Debug, Deserialize)]
    struct Borrowing<'a> {
        #[serde(borrow)]
        plain: Cow<'a, str>,
        #[serde(borrow)]
        stray: Cow<'a, str>,
    }
    let read: Borrowing<'_> =
        from_slice(b"{\"stray\":\"a\xffb \xc3\xa9\",\"plain\":\"ok \xc3\xa9\"}").unwrap();
    assert_eq!(read.stray, "a\u{fffd}b \u{e9}");
    assert_eq!(read.plain, "ok \u{e9}");
    let repeated = b"{\"skip\":\"\xe9\",\"keep\":\"first\",\"keep\":\"caf\xe9\"}";
    assert_eq!(
        crate::json::from_slice_last_wins::<Only>(repeated)
            .unwrap()
            .keep,
        "caf\u{fffd}"
    );
}

/// The last value of a repeated member keeps its exact number and text.
#[test]
fn last_wins_keeps_numbers_and_text_as_sent() {
    #[derive(Debug, Deserialize)]
    struct Kept {
        id: u64,
        low: i64,
        ratio: f64,
        large: f64,
        text: String,
    }
    let read: Kept = crate::json::from_slice_last_wins(
        br#"{"id":1,"id":18446744073709551615,"low":-9223372036854775808,"ratio":0.1,"large":1e300,"text":"a\"\\\n\u0001\u00e9\ud83d\ude00/"}"#,
    )
    .unwrap();
    assert_eq!(read.id, 18_446_744_073_709_551_615);
    assert_eq!(read.low, -9_223_372_036_854_775_808);
    assert_eq!(read.ratio, 0.1);
    assert_eq!(read.large, 1e300);
    assert_eq!(read.text, "a\"\\\n\u{1}\u{e9}\u{1f600}/");
}

#[test]
fn numbers_decode_to_the_same_values() {
    let numbers: Vec<f64> =
        from_str("[0.1, 1e2, 1.7976931348623157e308, 5e-324, 18446744073709551616, -0.0]").unwrap();
    assert_eq!(numbers[0], 0.1);
    assert_eq!(numbers[1], 100.0);
    assert_eq!(numbers[2], f64::MAX);
    assert_eq!(numbers[3], 5e-324);
    assert_eq!(numbers[4], 18446744073709551616.0);
    // `-0.0` decodes as `+0.0`; `serde_json` kept the sign.
    assert!(numbers[5] == 0.0 && numbers[5].is_sign_positive());
    let integers: Vec<i64> = from_str("[-9223372036854775808, 9223372036854775807]").unwrap();
    assert_eq!(integers, [i64::MIN, i64::MAX]);
    assert_eq!(
        from_str::<u64>("18446744073709551616").unwrap_err().kind(),
        JsonErrorKind::Data
    );
}

#[test]
fn repeated_map_keys_keep_the_last_value() {
    let map: BTreeMap<String, u8> = from_str(r#"{"a":1,"b":2,"a":3}"#).unwrap();
    assert_eq!(map.get("a"), Some(&3));
    assert_eq!(map.len(), 2);
}

/// A repeated member of a derived struct keeps its last value, at any depth
/// and whatever the earlier ones held.
#[test]
fn last_wins_reads_repeated_struct_members() {
    #[derive(Debug, Deserialize, PartialEq)]
    struct Page {
        status: u8,
        rows: Vec<Entry>,
    }
    #[derive(Debug, Deserialize, PartialEq)]
    struct Entry {
        name: String,
    }
    let page = |status: u8, names: &[&str]| Page {
        status,
        rows: names
            .iter()
            .map(|name| Entry {
                name: name.to_string(),
            })
            .collect(),
    };
    let read = |input: &str| from_slice_last_wins::<Page>(input.as_bytes());
    assert_eq!(
        read(r#"{"status":1,"rows":[{"name":"a"}]}"#).unwrap(),
        page(1, &["a"])
    );
    assert_eq!(
        read(r#"{"status":"x","rows":7,"rows":[{"name":1,"name":"b"},{"name":"c"}],"status":2}"#)
            .unwrap(),
        page(2, &["b", "c"])
    );
    let error = read(r#"{"status":1,"status":"x","rows":[]}"#).unwrap_err();
    assert_eq!(error.kind(), JsonErrorKind::Data);
    assert_eq!(error.line(), Some(1));
    assert_eq!(read("{").unwrap_err().kind(), JsonErrorKind::UnexpectedEnd);
    assert_eq!(read("nope").unwrap_err().kind(), JsonErrorKind::Syntax);
}

#[test]
fn escapes_and_non_bmp_characters_decode() {
    let text: String = from_str(r#""\u00e9\ud83d\ude00\n\"\\\/""#).unwrap();
    assert_eq!(text, "é😀\n\"\\/");
    assert!(from_str::<String>(r#""\ud800""#).is_err());
}

/// Encoded bytes are exactly what `serde_json` wrote.
#[test]
fn encoding_writes_the_same_bytes() {
    #[derive(Serialize)]
    struct Body<'a> {
        text: &'a str,
        int: i64,
        float: f64,
        whole: f64,
        none: Option<u8>,
        list: Vec<bool>,
    }
    let body = Body {
        text: "a\"b\\c\n\t\u{1}\u{7f}\u{2028}é😀/<>&\r\u{8}\u{c}",
        int: -42,
        float: 0.1,
        whole: 3.0,
        none: None,
        list: vec![true, false],
    };
    assert_eq!(
        to_string(&body).unwrap(),
        "{\"text\":\"a\\\"b\\\\c\\n\\t\\u0001\u{7f}\u{2028}é😀/<>&\\r\\b\\f\",\"int\":-42,\"float\":0.1,\"whole\":3.0,\"none\":null,\"list\":[true,false]}"
    );
    let numbers = [1.5e300, 1e-7, 123456789.0, 1e21, 1e15, 2.5e-5, f64::NAN];
    assert_eq!(
        to_vec(&numbers).unwrap(),
        b"[1.5e+300,1e-7,123456789.0,1e+21,1000000000000000.0,0.000025,null]"
    );
}

/// A body built as a tree keeps its member order and number forms.
#[test]
fn encoding_a_tree_writes_the_same_bytes() {
    let body = serde_json::json!({
        "z": 1, "a": {"text": "a\"b\\é/", "none": null}, "m": [true, 2.0, u64::MAX, i64::MIN, 0.1]
    });
    assert_eq!(
        to_string(&body).unwrap(),
        "{\"z\":1,\"a\":{\"text\":\"a\\\"b\\\\é/\",\"none\":null},\"m\":[true,2.0,18446744073709551615,-9223372036854775808,0.1]}"
    );
}

/// A value a plugin stored with `serde_json` before it used this module, or
/// stores with this module now, is read back unchanged.
#[test]
fn stored_values_are_read_whichever_side_wrote_them() {
    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    struct Stored {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page_url: Option<String>,
        episode: Option<i32>,
        torrent_id: i64,
        window: u64,
        ratio: Option<f64>,
        cursor: (u32, String),
    }
    let texts = [
        String::new(),
        "https://fixture.invalid/a?b=1&c=%20d/é日本😀".to_string(),
        (0..=0x7f_u8).map(char::from).collect::<String>(),
        "\u{2028}\u{2029}\u{feff}\u{10ffff}\\\"/".to_string(),
        r#"{"nested":"{\"q\":\"a\\nb\"}"}"#.to_string(),
    ];
    let ratios = [
        None,
        Some(0.0),
        Some(-0.0),
        Some(0.1),
        Some(1.5),
        Some(2.0),
        Some(1.0 / 3.0),
        Some(f64::MIN_POSITIVE),
        Some(f64::MAX),
        Some(9_007_199_254_740_993.0),
    ];
    for text in &texts {
        for ratio in ratios {
            for (episode, torrent_id, window) in
                [(None, i64::MIN, 0), (Some(i32::MIN), i64::MAX, u64::MAX)]
            {
                let stored = Stored {
                    url: text.clone(),
                    page_url: episode.map(|_| text.clone()),
                    episode,
                    torrent_id,
                    window,
                    ratio,
                    cursor: (7, text.clone()),
                };
                let before = serde_json::to_string(&stored).unwrap();
                assert_eq!(from_str::<Stored>(&before).unwrap(), stored);
                assert_eq!(to_string(&stored).unwrap(), before);
            }
        }
    }
}

#[test]
fn an_owned_loose_value_keeps_its_kind() {
    use crate::json::loose::{Loose, LooseOwned};
    let rows: Vec<LooseOwned> =
        from_str(r#"["a\n", 7, -1.5, true, null, [], [1], {"k": 1}]"#).unwrap();
    assert_eq!(
        rows.into_iter().map(|row| row.0).collect::<Vec<_>>(),
        [
            Loose::Str("a\n".into()),
            Loose::Number(7.into()),
            Loose::Number(serde_json::Number::from_f64(-1.5).unwrap()),
            Loose::Bool(true),
            Loose::Null,
            Loose::Array { empty: true },
            Loose::Array { empty: false },
            Loose::Object,
        ]
    );
    assert_eq!(LooseOwned::default().0, Loose::Null);
}

#[test]
fn loose_shapes_read_in_one_pass() {
    use crate::json::shape::{ArrayOr, ObjectOr};
    #[derive(Debug, Deserialize, PartialEq)]
    struct Item<'a> {
        name: &'a str,
    }
    let rows: ArrayOr<ObjectOr<Item<'_>>> =
        from_str(r#"[{"name":"a"}, 7, null, ["x"], "s", true, {"name":"b","more":{"k":[1]}}]"#)
            .unwrap();
    let names: Vec<&str> = rows
        .into_array()
        .unwrap()
        .into_iter()
        .filter_map(ObjectOr::into_object)
        .map(|item| item.name)
        .collect();
    assert_eq!(names, ["a", "b"]);
    for other in ["{}", "{\"a\":[1]}", "null", "1", "\"x\"", "false", "-2.5"] {
        assert_eq!(from_str::<ArrayOr<u8>>(other).unwrap(), ArrayOr::Other);
    }
    assert_eq!(
        from_str::<ObjectOr<Item<'_>>>("[1]").unwrap(),
        ObjectOr::Other
    );
    assert_eq!(
        from_str::<ArrayOr<Item<'_>>>(r#"[{"name":1}]"#)
            .unwrap_err()
            .kind(),
        JsonErrorKind::Data
    );
    let deep = format!("[{}]", nested(127));
    assert_eq!(
        from_str::<ArrayOr<serde_json::Value>>(&deep)
            .unwrap_err()
            .kind(),
        JsonErrorKind::TooDeep
    );
}

crate::json::loose_object! {
    struct Probe<'a> {
        text: crate::json::loose::Loose<'a> = "Text",
        text_lower: crate::json::loose::Loose<'a> = "text",
        rows: crate::json::shape::ArrayOr<u8> = "Rows",
    }
}

#[test]
fn loose_objects_keep_the_last_member_and_its_kind() {
    use crate::json::loose::Loose;
    let probe: Probe<'_> = from_str(
        r#"{"Text":1,"skip":{"a":[1,{"b":2}]},"Text":"two","text":null,"Rows":[1,2],"Ro\u0077s":[3]}"#,
    )
    .unwrap();
    assert_eq!(probe.text, Some(Loose::Str(Cow::Borrowed("two"))));
    assert_eq!(probe.text_lower, Some(Loose::Null));
    assert_eq!(
        probe.rows,
        Some(crate::json::shape::ArrayOr::Array(vec![3]))
    );
    let kinds: Vec<Loose<'_>> =
        from_str(r#"[true, -3, 18446744073709551615, 2.50, 1e2, "e\u00e9", [], [0], {}]"#).unwrap();
    let printed: Vec<String> = kinds
        .iter()
        .map(|value| match value {
            Loose::Number(number) => number.to_string(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        printed,
        [
            "Bool(true)",
            "-3",
            "18446744073709551615",
            "2.5",
            "100.0",
            "Str(\"eé\")",
            "Array { empty: true }",
            "Array { empty: false }",
            "Object",
        ]
    );
    assert!(matches!(kinds[5], Loose::Str(Cow::Owned(_))));
    for other in ["1", "null", "true", "\"x\""] {
        assert_eq!(
            from_str::<Probe<'_>>(other).unwrap_err().kind(),
            JsonErrorKind::Data,
            "{other}"
        );
    }
    let none: crate::json::shape::ObjectOr<Probe<'_>> = from_str("7").unwrap();
    assert!(none.into_object().is_none());
}

crate::json::loose_object! {
    struct Positional<'a> {
        id: u8 = "id" | null,
        name: crate::json::loose::Loose<'a> = "name",
        tags: Vec<u8> = "tags",
    }
}

/// An array fills the fields in declared order, as a derived struct does.
#[test]
fn loose_objects_read_an_array_by_position() {
    use crate::json::loose::Loose;
    let empty: Positional<'_> = from_str("[]").unwrap();
    assert_eq!((empty.id, empty.name, empty.tags), (None, None, None));
    let short: Positional<'_> = from_str("[null, null]").unwrap();
    assert_eq!(
        (short.id, short.name, short.tags),
        (None, Some(Loose::Null), None)
    );
    let full: Positional<'_> = from_str(r#"[7, "a", [1, 2]]"#).unwrap();
    assert_eq!(full.id, Some(7));
    assert_eq!(full.name, Some(Loose::Str(Cow::Borrowed("a"))));
    assert_eq!(full.tags, Some(vec![1, 2]));
    for refused in [r#"["x"]"#, r#"[7, "a", null]"#, r#"[7, "a", [1], 0]"#] {
        assert_eq!(
            from_str::<Positional<'_>>(refused).unwrap_err().kind(),
            JsonErrorKind::Data,
            "{refused}"
        );
        assert_eq!(
            crate::json::legacy::from_str::<Positional<'_>>(refused)
                .unwrap_err()
                .kind(),
            JsonErrorKind::Data,
            "{refused}"
        );
    }
    let rows: Vec<Positional<'_>> = from_str(r#"[[], {"id": 3}, [4]]"#).unwrap();
    let ids: Vec<Option<u8>> = rows.iter().map(|row| row.id).collect();
    assert_eq!(ids, [None, Some(3), Some(4)]);
}

#[test]
fn array_or_object_reads_either_and_skips_the_rest() {
    use crate::json::shape::ArrayOrObject;
    type Root = ArrayOrObject<u8, std::collections::BTreeMap<String, u8>>;
    assert_eq!(
        from_str::<Root>("[1,2]").unwrap(),
        ArrayOrObject::Array(vec![1, 2])
    );
    assert_eq!(
        from_str::<Root>(r#"{"a":3}"#).unwrap(),
        ArrayOrObject::Object([("a".to_string(), 3)].into())
    );
    for other in ["null", "true", "-1", "1.5", "\"x\""] {
        assert_eq!(
            from_str::<Root>(other).unwrap(),
            ArrayOrObject::Other,
            "{other}"
        );
    }
    assert_eq!(
        from_str::<Root>("[300]").unwrap_err().kind(),
        JsonErrorKind::Data
    );
}

/// Only a member's last value has to fit its type, at any depth.
#[test]
fn loose_objects_let_a_later_value_replace_one_that_does_not_fit() {
    fn read(input: &str) -> Result<Vec<Positional<'_>>, crate::json::JsonError> {
        from_str(input)
    }
    let ids = |input: &str| -> Vec<Option<u8>> {
        read(input).unwrap().iter().map(|row| row.id).collect()
    };
    // `id` may be null, `tags` may not.
    for bad in [
        r#""x""#,
        "{}",
        "[]",
        "true",
        "300",
        "-1",
        "1.5",
        r#"{"id":[{}]}"#,
    ] {
        assert_eq!(
            ids(&format!(
                r#"[{{"id":{bad},"name":"a","id":41}},{{"id":2}}]"#
            )),
            [Some(41), Some(2)],
            "{bad}"
        );
        assert_eq!(
            ids(&format!(r#"[{{"id":{bad},"id":null}}]"#)),
            [None],
            "{bad}"
        );
        for refused in [
            format!(r#"[{{"id":41,"id":{bad}}}]"#),
            format!(r#"[{{"id":{bad},"id":{bad}}}]"#),
            format!(r#"[{{"id":{bad}}}]"#),
            format!(r#"[{{"id":{bad},"id":41}},{{"id":{bad}}}]"#),
        ] {
            assert_eq!(
                read(&refused).unwrap_err().kind(),
                JsonErrorKind::Data,
                "{refused}"
            );
        }
    }
    for bad in ["null", "7", r#"{"a":[1]}"#, r#"["x"]"#, "[1,[2]]"] {
        let replaced = format!(r#"[{{"tags":{bad},"tags":[1,2]}}]"#);
        let rows = read(&replaced).unwrap();
        assert_eq!(rows[0].tags, Some(vec![1, 2]), "{bad}");
        for refused in [
            format!(r#"[{{"tags":[1],"tags":{bad}}}]"#),
            format!(r#"[{{"tags":{bad},"tags":{bad}}}]"#),
        ] {
            assert_eq!(
                read(&refused).unwrap_err().kind(),
                JsonErrorKind::Data,
                "{refused}"
            );
        }
    }
    // Two members refused at once, each replaced.
    let rows = read(r#"[{"id":"x","tags":7,"tags":[3],"\u0069d":5}]"#).unwrap();
    assert_eq!(
        (rows[0].id, rows[0].tags.as_deref()),
        (Some(5), Some(&[3][..]))
    );
    // The error keeps the position of the value first refused.
    let error = read("[{\"id\":1},\n{\"id\":\"x\",\"id\":true}]").unwrap_err();
    assert_eq!(error.line(), Some(2));
}

crate::json::loose_object! {
    struct Outer<'a> {
        row: crate::json::shape::ObjectOr<Positional<'a>> = "row",
        rows: crate::json::shape::ArrayOr<Positional<'a>> = "rows",
    }
}

#[test]
fn a_replaced_value_may_hold_or_sit_inside_other_loose_objects() {
    use crate::json::loose::Loose;
    let outer: Outer<'_> = from_str(
        r#"{"rows":[{"id":"x"}],"row":{"id":{},"name":"kept","id":4},"rows":[{"tags":1,"tags":[9]}]}"#,
    )
    .unwrap();
    let row = outer.row.unwrap().into_object().unwrap();
    assert_eq!(row.id, Some(4));
    assert_eq!(row.name, Some(Loose::Str(Cow::Borrowed("kept"))));
    assert_eq!(
        outer.rows.unwrap().into_array().unwrap()[0].tags,
        Some(vec![9])
    );
    assert_eq!(
        from_str::<Outer<'_>>(r#"{"row":{"id":1,"id":{}}}"#)
            .unwrap_err()
            .kind(),
        JsonErrorKind::Data
    );
    // A value read again borrows from the answer, or owns what had escapes.
    let row: Positional<'_> = from_str(r#"{"id":{},"name":"plain","id":4}"#).unwrap();
    assert!(matches!(row.name, Some(Loose::Str(Cow::Borrowed("plain")))));
    let row: Positional<'_> = from_str(r#"{"id":{},"name":"a \"b\" \u00e9","id":4}"#).unwrap();
    assert_eq!(row.name.unwrap().as_str(), Some("a \"b\" \u{e9}"));
    // The second read finds no less wrong with the rest of the answer.
    for refused in [
        r#"{"row":{"id":{},"id":4}"#.to_string(),
        r#"{"row":{"id":{},"id":4}} x"#.to_string(),
        format!(r#"{{"row":{{"id":{{}},"id":4,"tags":{}}}}}"#, nested(200)),
    ] {
        assert!(from_str::<Outer<'_>>(&refused).is_err(), "{refused}");
    }
}

/// A repeated member of a derived struct is still refused.
#[test]
fn derived_structs_beside_loose_objects_refuse_repeated_members() {
    #[derive(Debug, Deserialize)]
    struct Page<'a> {
        #[serde(borrow)]
        rows: Vec<Positional<'a>>,
    }
    let page: Page<'_> = from_str(r#"{"rows":[{"id":[],"id":1}]}"#).unwrap();
    assert_eq!(page.rows[0].id, Some(1));
    assert_eq!(
        from_str::<Page<'_>>(r#"{"rows":[{"id":1}],"rows":[]}"#)
            .unwrap_err()
            .kind(),
        JsonErrorKind::Data
    );
}
