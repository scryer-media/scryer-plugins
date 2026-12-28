//! Arrays and maps whose elements are decoded one at a time.
//!
//! A provider answers with an envelope around a long list. Decoding the list
//! whole holds every element at once. A [`Document`] decodes the envelope only:
//! a member typed [`Elements`], [`ElementsOr`] or [`Members`] is checked for
//! syntax and remembered by its place in the body, and decodes its elements as
//! it is iterated. So an answer costs its body and one element, and a member
//! behind the list is known before the first element is decoded.
//!
//! An answer that does not decode fails with the error decoding it whole gives,
//! position included. An element that does not fit its type is found when the
//! iteration reaches it: the iterator returns [`Refused`], and
//! [`Document::refusal`] names the cause. A caller that must know before it
//! acts on the first element uses [`Document::read_proved`].
//!
//! ```
//! use scryer_plugin_pdk::json::lazy::{Document, Elements};
//!
//! #[derive(serde::Deserialize)]
//! struct Page<'a> {
//!     #[serde(borrow)]
//!     items: Elements<'a, u32>,
//!     total: u32,
//! }
//!
//! let body = Document::from_text(r#"{"items":[1,2,"x"],"total":3}"#);
//! let page: Page<'_> = body.read().unwrap();
//! assert_eq!(page.total, 3);
//! let mut items = page.items.iter();
//! assert_eq!(items.next(), Some(Ok(1)));
//! assert_eq!(items.next(), Some(Ok(2)));
//! assert!(items.next().unwrap().is_err());
//! assert_eq!(
//!     body.refusal::<Page<'_>>().kind(),
//!     scryer_plugin_pdk::json::JsonErrorKind::Data
//! );
//! ```

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::marker::PhantomData;

use serde::Deserialize;
use serde::de::value::BorrowedStrDeserializer;
use serde::de::{self, Deserializer, IgnoredAny, IntoDeserializer, SeqAccess, Visitor};

use super::depth::{Lists, part_of};
use super::shape::{ArrayOr, ArrayOrObject};
use super::{JsonError, JsonErrorKind, Limits, check_size, decode_text, from_bytes};

/// Marks a decode as that of a list read lazily, for the crate's own
/// deserializer. Any other deserializer hands it a newtype, which the visitors
/// here refuse: a list has no elements to give outside a [`Document`].
pub(crate) const LIST: &str = "$scryer_plugin_pdk::json::lazy::List";

/// One JSON answer, held as its body.
///
/// The body is borrowed. Only one that is not valid UTF-8 is copied, with each
/// stray byte replaced by U+FFFD.
#[derive(Clone)]
pub struct Document<'b> {
    bytes: &'b [u8],
    text: Cow<'b, str>,
}

impl fmt::Debug for Document<'_> {
    /// The size only: a body can hold a key.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Document")
            .field("bytes", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

impl<'b> Document<'b> {
    /// An answer of [`Limits::DEFAULT`] size at most; [`read`](Self::read)
    /// refuses a larger one.
    pub fn new(bytes: &'b [u8]) -> Self {
        let text = if check_size(bytes.len(), Limits::DEFAULT).is_ok() {
            String::from_utf8_lossy(bytes)
        } else {
            Cow::Borrowed("")
        };
        Self { bytes, text }
    }

    /// [`new`](Self::new) for a body that is text already.
    pub fn from_text(text: &'b str) -> Self {
        Self {
            bytes: text.as_bytes(),
            text: Cow::Borrowed(text),
        }
    }

    /// The body as it was received.
    pub fn bytes(&self) -> &'b [u8] {
        self.bytes
    }

    /// Decodes the envelope `T`. Its lists are checked for syntax, and their
    /// elements left for the iteration.
    pub fn read<'d, T: Deserialize<'d>>(&'d self) -> Result<T, JsonError> {
        check_size(self.bytes.len(), Limits::DEFAULT)?;
        let text: &'d str = &self.text;
        decode_text(text, Limits::DEFAULT, 0, Lists::Placed { text })
            // Reading the lists too tells which fault comes first.
            .map_err(|error| self.fault::<T>().unwrap_or(error))
    }

    /// [`read`](Self::read), after decoding and dropping every element once,
    /// so that none is refused later. For a caller that must know a page is
    /// sound before it uses the first row. It costs a second decode of each
    /// element, and no memory.
    pub fn read_proved<'d, T: Deserialize<'d>>(&'d self) -> Result<T, JsonError> {
        match self.fault::<T>() {
            Some(error) => Err(error),
            None => self.read(),
        }
    }

    /// Why an element of a list in `T` was [`Refused`]: the error decoding the
    /// whole answer gives.
    pub fn refusal<'d, T: Deserialize<'d>>(&'d self) -> JsonError {
        self.fault::<T>()
            .unwrap_or_else(|| JsonError::bare(JsonErrorKind::Data))
    }

    /// The first fault in the answer, its elements included, one of which is
    /// held at a time. A caller that refuses an answer for what its envelope
    /// says asks this first when an answer that does not decode has an error
    /// of its own.
    pub fn fault<'d, T: Deserialize<'d>>(&'d self) -> Option<JsonError> {
        from_bytes::<T>(self.bytes, Limits::DEFAULT, Lists::Checked).err()
    }
}

/// An element does not fit its type. [`Document::refusal`] says why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused;

impl fmt::Display for Refused {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an element does not match the expected shape")
    }
}

impl std::error::Error for Refused {}

/// Where a list stands in its document.
#[derive(Clone, Copy, Debug)]
struct Place<'a> {
    /// The document.
    text: &'a str,
    /// The list, brackets included.
    raw: &'a str,
    /// The containers around the list.
    level: usize,
}

impl<'a> Place<'a> {
    const fn empty(raw: &'static str) -> Self {
        Self {
            text: raw,
            raw,
            level: 0,
        }
    }

    fn element<T: Deserialize<'a>>(&self, raw: &str) -> Result<T, Refused> {
        let raw = part_of(self.text, raw).ok_or(Refused)?;
        decode_text(
            raw,
            Limits::DEFAULT,
            self.level + 1,
            Lists::Placed { text: self.text },
        )
        .map_err(|_| Refused)
    }
}

/// Hands a [`Place`] to a visitor through serde's own interface.
pub(crate) struct Placed<'de, E> {
    text: &'de str,
    raw: &'de str,
    level: usize,
    step: u8,
    error: PhantomData<E>,
}

impl<'de, E> Placed<'de, E> {
    pub(crate) fn new(text: &'de str, raw: &'de str, level: usize) -> Self {
        Self {
            text,
            raw,
            level,
            step: 0,
            error: PhantomData,
        }
    }
}

impl<'de, E: de::Error> SeqAccess<'de> for Placed<'de, E> {
    type Error = E;

    fn next_element_seed<S: de::DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, E> {
        let step = self.step;
        self.step = step.saturating_add(1);
        match step {
            0 => seed.deserialize(BorrowedStrDeserializer::new(self.text)),
            1 => seed.deserialize(BorrowedStrDeserializer::new(self.raw)),
            2 => seed.deserialize(self.level.into_deserializer()),
            _ => return Ok(None),
        }
        .map(Some)
    }
}

fn place<'de, A: SeqAccess<'de>>(mut parts: A) -> Result<Place<'de>, A::Error> {
    let missing = || de::Error::custom("a list could not be placed");
    Ok(Place {
        text: parts.next_element()?.ok_or_else(missing)?,
        raw: parts.next_element()?.ok_or_else(missing)?,
        level: parts.next_element()?.ok_or_else(missing)?,
    })
}

/// Decodes a `T` and drops it. A `Vec` of these takes no memory.
struct Checked<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Checked<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(|_| Self(PhantomData))
    }
}

/// A list type: how it takes its place, and how it checks its elements.
macro_rules! list {
    ($name:ident<$lt:lifetime, $t:ident $(, $o:ident)?>, $expecting:literal,
     |$place:ident| $placed:expr, |$deserializer:ident| $checked:expr) => {
        impl<'de: $lt, $lt, $t: Deserialize<'de> $(, $o: Deserialize<'de>)?> Deserialize<'de>
            for $name<$lt, $t $(, $o)?>
        {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct ListVisitor<$lt, $t $(, $o)?>(PhantomData<(&$lt str, $t $(, $o)?)>);

                impl<'de: $lt, $lt, $t: Deserialize<'de> $(, $o: Deserialize<'de>)?> Visitor<'de>
                    for ListVisitor<$lt, $t $(, $o)?>
                {
                    type Value = $name<$lt, $t $(, $o)?>;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str($expecting)
                    }

                    fn visit_seq<A: SeqAccess<'de>>(
                        self,
                        parts: A,
                    ) -> Result<Self::Value, A::Error> {
                        let $place = place(parts)?;
                        $placed
                    }

                    fn visit_some<D: Deserializer<'de>>(
                        self,
                        $deserializer: D,
                    ) -> Result<Self::Value, D::Error> {
                        $checked
                    }
                }

                deserializer.deserialize_newtype_struct(LIST, ListVisitor(PhantomData))
            }
        }
    };
}

/// A JSON array whose elements are decoded as it is iterated.
pub struct Elements<'a, T> {
    place: Place<'a>,
    element: PhantomData<fn() -> T>,
}

impl<T> Elements<'_, T> {
    const fn none() -> Self {
        Self {
            place: Place::empty("[]"),
            element: PhantomData,
        }
    }
}

impl<T> Default for Elements<'_, T> {
    /// An empty array, for an absent member.
    fn default() -> Self {
        Self::none()
    }
}

impl<T> fmt::Debug for Elements<'_, T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Elements")
    }
}

list!(
    Elements<'a, T>,
    "an array read through a Document",
    |place| if place.raw.starts_with('[') {
        Ok(Elements {
            place,
            element: PhantomData,
        })
    } else {
        Err(de::Error::custom("not an array"))
    },
    |deserializer| Vec::<Checked<T>>::deserialize(deserializer).map(|_| Elements::none())
);

impl<'a, T> Elements<'a, T> {
    /// How many elements the array has. Counts them without decoding any.
    pub fn count(&self) -> usize {
        sonic_rs::to_array_iter(self.place.raw)
            .take_while(Result::is_ok)
            .count()
    }

    /// The elements in order, each decoded when it is asked for.
    pub fn iter(&self) -> ElementIter<'a, T> {
        ElementIter {
            place: self.place,
            raw: Some(sonic_rs::to_array_iter(self.place.raw)),
            element: PhantomData,
        }
    }
}

/// Iterates [`Elements`]. Ends after the first element that is [`Refused`].
pub struct ElementIter<'a, T> {
    place: Place<'a>,
    raw: Option<sonic_rs::ArrayJsonIter<'a>>,
    element: PhantomData<fn() -> T>,
}

impl<'a, T: Deserialize<'a>> Iterator for ElementIter<'a, T> {
    type Item = Result<T, Refused>;

    fn next(&mut self) -> Option<Self::Item> {
        let element = match self.raw.as_mut()?.next()? {
            Ok(raw) => self.place.element(raw.as_raw_str()),
            Err(_) => Err(Refused),
        };
        if element.is_err() {
            self.raw = None;
        }
        Some(element)
    }
}

impl<'a, T: Deserialize<'a>> ElementIter<'a, T> {
    /// Decodes the elements left and drops each, for a caller that wants no
    /// more of them but still refuses an answer with a bad one.
    pub fn check_rest(mut self) -> Result<(), Refused> {
        self.try_for_each(|element| element.map(drop))
    }
}

/// Any JSON value: an array is iterated as [`Elements`], an object decodes as
/// `O`, and any other value is skipped. The lazy form of
/// [`ArrayOrObject`](super::shape::ArrayOrObject) and, left with its default
/// `O`, of [`ArrayOr`](super::shape::ArrayOr).
#[derive(Debug)]
pub enum ElementsOr<'a, T, O = IgnoredAny> {
    /// The value was an array.
    Array(Elements<'a, T>),
    /// The value was an object.
    Object(O),
    /// The value was neither.
    Other,
}

impl<'a, T, O> ElementsOr<'a, T, O> {
    /// The elements, when the value was an array.
    pub fn into_elements(self) -> Option<Elements<'a, T>> {
        match self {
            Self::Array(elements) => Some(elements),
            Self::Object(_) | Self::Other => None,
        }
    }
}

list!(
    ElementsOr<'a, T, O>,
    "a value read through a Document",
    |place| match place.raw.as_bytes().first() {
        Some(b'[') => Ok(ElementsOr::Array(Elements {
            place,
            element: PhantomData,
        })),
        Some(b'{') => decode_text(
            place.raw,
            Limits::DEFAULT,
            place.level,
            Lists::Placed { text: place.text }
        )
        .map(ElementsOr::Object)
        .map_err(de::Error::custom),
        // A value no element is read from still has to be one that decodes.
        _ => decode_text::<ArrayOr<IgnoredAny>>(
            place.raw,
            Limits::DEFAULT,
            place.level,
            Lists::Refused,
        )
        .map(|_| ElementsOr::Other)
        .map_err(de::Error::custom),
    },
    |deserializer| ArrayOrObject::<Checked<T>, O>::deserialize(deserializer).map(
        |value| match value {
            ArrayOrObject::Array(_) => ElementsOr::Array(Elements::none()),
            ArrayOrObject::Object(object) => ElementsOr::Object(object),
            ArrayOrObject::Other => ElementsOr::Other,
        }
    )
);

/// A JSON object used as a map, whose values are decoded as it is iterated, in
/// the order they were sent. A repeated name counts once, with its last value,
/// as it does in a `HashMap`.
pub struct Members<'a, T> {
    place: Place<'a>,
    value: PhantomData<fn() -> T>,
}

impl<T> fmt::Debug for Members<'_, T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Members")
    }
}

list!(
    Members<'a, T>,
    "a map read through a Document",
    |place| if place.raw.starts_with('{') {
        Ok(Members {
            place,
            value: PhantomData,
        })
    } else {
        Err(de::Error::custom("not a map"))
    },
    |deserializer| {
        HashMap::<String, Checked<T>>::deserialize(deserializer).map(|_| Members {
            place: Place::empty("{}"),
            value: PhantomData,
        })
    }
);

impl<'a, T> Members<'a, T> {
    /// The values in order, each decoded when it is asked for. The names are
    /// read once beforehand, and only repeated ones are kept.
    pub fn values(&self) -> MemberIter<'a, T> {
        let mut names = HashSet::new();
        let mut last = HashMap::new();
        for (index, member) in sonic_rs::to_object_iter(self.place.raw).enumerate() {
            let Ok((name, _)) = member else {
                break;
            };
            if names.contains(&name) {
                last.insert(name, index);
            } else {
                names.insert(name);
            }
        }
        MemberIter {
            place: self.place,
            raw: Some(sonic_rs::to_object_iter(self.place.raw).enumerate()),
            last,
            value: PhantomData,
        }
    }
}

/// Iterates [`Members`]. Ends after the first value that is [`Refused`].
pub struct MemberIter<'a, T> {
    place: Place<'a>,
    raw: Option<std::iter::Enumerate<sonic_rs::ObjectJsonIter<'a>>>,
    /// The last place of each repeated name.
    last: HashMap<Cow<'a, str>, usize>,
    value: PhantomData<fn() -> T>,
}

impl<'a, T: Deserialize<'a>> Iterator for MemberIter<'a, T> {
    type Item = Result<T, Refused>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (index, member) = self.raw.as_mut()?.next()?;
            let (value, replaced) = match member {
                Ok((name, raw)) => (
                    self.place.element(raw.as_raw_str()),
                    self.last.get(&name).is_some_and(|last| *last != index),
                ),
                Err(_) => (Err(Refused), false),
            };
            if value.is_err() {
                self.raw = None;
            } else if replaced {
                continue;
            }
            return Some(value);
        }
    }
}

#[cfg(test)]
mod tests;
