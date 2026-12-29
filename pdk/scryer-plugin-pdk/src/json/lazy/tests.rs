use std::borrow::Cow;
use std::cell::Cell;

use serde::{Deserialize, Deserializer};

use super::*;
use crate::json::loose_object;
use crate::json::shape::ObjectOr;

#[derive(Debug, Deserialize, PartialEq)]
struct Item<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    size: u64,
}

#[derive(Debug, Deserialize)]
struct Page<'a> {
    #[serde(borrow, default)]
    items: Elements<'a, Item<'a>>,
    total: Option<u64>,
}

fn names(elements: &Elements<'_, Item<'_>>) -> Vec<String> {
    elements
        .iter()
        .map(|item| item.unwrap().name.into_owned())
        .collect()
}

#[test]
fn a_member_behind_the_list_is_known_before_the_first_element() {
    let body = Document::new(
        br#" {"items" : [ {"name":"one","size":1}, {"name":"t\two \u00e9","size":2} ], "total":7} "#,
    );
    let page: Page<'_> = body.read().unwrap();

    assert_eq!(page.total, Some(7));
    assert_eq!(page.items.count(), 2);
    let items: Vec<Item<'_>> = page.items.iter().map(Result::unwrap).collect();
    assert!(matches!(items[0].name, Cow::Borrowed("one")));
    assert_eq!(items[1].name, "t\two \u{e9}");
    assert_eq!(items[1].size, 2);
}

#[test]
fn an_empty_or_absent_list_has_no_elements() {
    for text in [r#"{"items":[]}"#, r#"{"items":[ ]}"#, "{}"] {
        let body = Document::from_text(text);
        let page: Page<'_> = body.read().unwrap();
        assert_eq!(page.items.count(), 0, "{text}");
        assert!(page.items.iter().next().is_none(), "{text}");
    }
}

/// The element decode happens when the element is asked for, and not before.
#[test]
fn elements_are_decoded_one_at_a_time() {
    thread_local!(static DECODED: Cell<usize> = const { Cell::new(0) });
    struct Counted;
    impl<'de> Deserialize<'de> for Counted {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            u8::deserialize(deserializer)?;
            DECODED.set(DECODED.get() + 1);
            Ok(Self)
        }
    }

    let body = Document::from_text("[1,2,3]");
    let elements: Elements<'_, Counted> = body.read().unwrap();
    assert_eq!(elements.count(), 3);
    assert_eq!(DECODED.get(), 0);
    let mut iter = elements.iter();
    for expected in 1..=3 {
        assert!(iter.next().unwrap().is_ok());
        assert_eq!(DECODED.get(), expected);
    }
    assert!(iter.next().is_none());
}

/// What an answer fails with, whether the envelope or an element is at fault.
fn failure(text: &str) -> String {
    let body = Document::from_text(text);
    let error = match body.read::<Page<'_>>() {
        Err(error) => error,
        Ok(page) => {
            page.items.iter().check_rest().unwrap_err();
            body.refusal::<Page<'_>>()
        }
    };
    let proved = body.read_proved::<Page<'_>>().unwrap_err();
    assert_eq!(error.to_string(), proved.to_string());
    assert_eq!(error.kind(), proved.kind());
    format!("{:?}: {error}", error.kind())
}

#[test]
fn a_failure_names_the_place_a_whole_decode_names() {
    #[derive(Debug, Deserialize)]
    struct Whole<'a> {
        #[serde(borrow, default)]
        #[allow(dead_code)]
        items: Vec<Item<'a>>,
        #[allow(dead_code)]
        total: Option<u64>,
    }

    let places = [
        // Cut inside an element.
        r#"{"items":[{"name":"one","size":1},{"name":"tw"#,
        // An element of the wrong shape, then a syntax error behind it.
        "{\"items\":[{\"name\":\"one\",\"size\":1},\n{\"name\":2,\"size\":1}] oops",
        // A member behind the list that does not fit.
        r#"{"items":[{"name":"one","size":1}],"total":"x"}"#,
        // No list at all.
        r#"{"items":7}"#,
    ]
    .map(|text| {
        let whole = crate::json::from_str::<Whole<'_>>(text).unwrap_err();
        assert_eq!(failure(text), format!("{:?}: {whole}", whole.kind()));
        (whole.line().unwrap(), whole.column().unwrap())
    });
    assert_eq!(places, [(1, 45), (2, 9), (1, 46), (1, 10)]);
}

#[test]
fn iteration_ends_at_a_refused_element() {
    let body = Document::from_text(r#"["a",1,"b"]"#);
    let elements: Elements<'_, String> = body.read().unwrap();
    let read: Vec<_> = elements.iter().collect();
    assert_eq!(read, [Ok("a".to_string()), Err(Refused)]);
    assert_eq!(elements.iter().check_rest(), Err(Refused));
    assert_eq!(
        body.refusal::<Elements<'_, String>>().kind(),
        JsonErrorKind::Data
    );
}

/// Levels count from the top of the document, not from the element.
#[test]
fn an_element_nests_as_deep_as_the_document_allows() {
    let nested = |levels: usize| format!("{}1{}", "[".repeat(levels), "]".repeat(levels));

    let accepted = nested(127);
    let body = Document::from_text(&accepted);
    let elements: Elements<'_, serde_json::Value> = body.read().unwrap();
    assert!(elements.iter().next().unwrap().is_ok());

    let refused = nested(128);
    let body = Document::from_text(&refused);
    let elements: Elements<'_, serde_json::Value> = body.read().unwrap();
    assert_eq!(elements.iter().next(), Some(Err(Refused)));
    let error = body.refusal::<Elements<'_, serde_json::Value>>();
    assert_eq!(error.kind(), JsonErrorKind::TooDeep);
    assert_eq!(error.limit(), Some(127));
}

#[test]
fn a_stray_byte_costs_only_its_own_character() {
    let body = Document::new(b"{\"items\":[{\"name\":\"a\xffb\",\"size\":1}],\"total\":1}");
    let page: Page<'_> = body.read().unwrap();
    assert_eq!(names(&page.items), ["a\u{fffd}b"]);

    let body = Document::new(b"{\"items\":[{\"name\":\"a\xffb\",\"size\":\"x\"}]}");
    let page: Page<'_> = body.read().unwrap();
    assert!(page.items.iter().check_rest().is_err());
    assert_eq!(body.refusal::<Page<'_>>().kind(), JsonErrorKind::Data);
}

#[test]
fn an_answer_past_the_size_limit_is_refused() {
    let bytes = vec![b' '; Limits::DEFAULT.max_bytes + 1];
    let body = Document::new(&bytes);
    let error = body.read::<Page<'_>>().unwrap_err();
    assert_eq!(error.kind(), JsonErrorKind::TooLarge);
}

#[test]
fn a_list_beside_other_shapes() {
    type Rows<'a> = ElementsOr<'a, u8, ObjectOr<u8>>;

    let body = Document::from_text("[1,2]");
    let rows = body.read::<Rows<'_>>().unwrap().into_elements().unwrap();
    assert_eq!(rows.iter().collect::<Vec<_>>(), [Ok(1), Ok(2)]);

    #[derive(Debug, Deserialize)]
    struct Fault<'a> {
        #[serde(borrow)]
        error: &'a str,
    }
    let body = Document::from_text(r#"{"error":"no","more":[1]}"#);
    let answer: ElementsOr<'_, u8, Fault<'_>> = body.read().unwrap();
    assert!(matches!(answer, ElementsOr::Object(Fault { error: "no" })));

    for text in ["7", "null", "\"x\"", "true"] {
        let body = Document::from_text(text);
        assert!(matches!(
            body.read::<Rows<'_>>().unwrap(),
            ElementsOr::Other
        ));
    }
    let body = Document::from_text(r#"{"error":1}"#);
    let error = body.read::<ElementsOr<'_, u8, Fault<'_>>>().unwrap_err();
    assert_eq!(error.kind(), JsonErrorKind::Data);
    let body = Document::from_text(r#"{"error":1}"#);
    assert!(matches!(
        body.read::<ElementsOr<'_, u8>>().unwrap(),
        ElementsOr::Object(_)
    ));
}

loose_object! {
    struct Outer<'a> {
        groups: ElementsOr<'a, ObjectOr<Group<'a>>> = "groups",
        key: &'a str = "key",
    }
}

loose_object! {
    struct Group<'a> {
        rows: ElementsOr<'a, u8> = "rows",
        name: &'a str = "name",
    }
}

#[test]
fn a_list_may_sit_inside_the_elements_of_another() {
    let body = Document::from_text(
        r#"{"groups":0,"groups":[{"rows":[1,2],"name":"a"},5,{"name":"b","rows":[3]}],"key":"k"}"#,
    );
    let outer: Outer<'_> = body.read().unwrap();
    assert_eq!(outer.key, Some("k"));

    let mut read = Vec::new();
    for group in outer.groups.unwrap().into_elements().unwrap().iter() {
        let Some(group) = group.unwrap().into_object() else {
            continue;
        };
        for row in group.rows.unwrap().into_elements().unwrap().iter() {
            read.push((group.name.unwrap(), row.unwrap()));
        }
    }
    assert_eq!(read, [("a", 1), ("a", 2), ("b", 3)]);
}

/// Only the last value of a loose member has to fit, elements included.
#[test]
fn a_repeated_loose_member_keeps_its_last_list() {
    let body = Document::from_text(r#"{"groups":[{"name":1}],"key":2,"groups":[],"key":"k"}"#);
    let outer: Outer<'_> = body.read_proved().unwrap();
    assert_eq!(outer.key, Some("k"));
    assert_eq!(outer.groups.unwrap().into_elements().unwrap().count(), 0);

    let body = Document::from_text(r#"{"groups":[],"groups":[{"name":1}]}"#);
    let error = body.read_proved::<Outer<'_>>().unwrap_err();
    assert_eq!(error.kind(), JsonErrorKind::Data);
}

#[test]
fn a_map_reads_in_order_and_counts_a_repeated_name_once() {
    let body = Document::from_text(r#"{"b":1,"a":2,"b":3,"\u0061":4,"c":5}"#);
    let members: Members<'_, u8> = body.read().unwrap();
    let read: Vec<_> = members.values().collect();
    assert_eq!(read, [Ok(3), Ok(4), Ok(5)]);

    let body = Document::from_text(r#"{"b":1,"a":"x"}"#);
    let members: Members<'_, u8> = body.read().unwrap();
    assert_eq!(members.values().collect::<Vec<_>>(), [Ok(1), Err(Refused)]);
    assert_eq!(
        body.refusal::<Members<'_, u8>>().kind(),
        JsonErrorKind::Data
    );
    assert!(Document::from_text("[]").read::<Members<'_, u8>>().is_err());
}

/// A list outside a document has no elements to give, so it is refused rather
/// than read as empty.
#[test]
fn a_list_decoded_on_its_own_is_refused() {
    let error = crate::json::from_str::<Page<'_>>(r#"{"items":[]}"#).unwrap_err();
    assert_eq!(error.kind(), JsonErrorKind::Data);
}
