//! Loose third-party shapes, read in the same pass.
//!
//! Third-party APIs send an array where a plugin expects one, or something
//! else; a row that is an object, or something else. These types accept any
//! JSON value, decode the expected shape, and skip the rest without building
//! a tree.

use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// Any JSON value: an array's elements decode as `T`; any other value is
/// skipped.
#[derive(Clone, Debug, PartialEq)]
pub enum ArrayOr<T> {
    /// The value was an array.
    Array(Vec<T>),
    /// The value was not an array.
    Other,
}

impl<T> ArrayOr<T> {
    /// The elements, when the value was an array.
    pub fn into_array(self) -> Option<Vec<T>> {
        match self {
            Self::Array(items) => Some(items),
            Self::Other => None,
        }
    }

    /// The elements, when the value was an array.
    pub fn as_array(&self) -> Option<&[T]> {
        match self {
            Self::Array(items) => Some(items),
            Self::Other => None,
        }
    }
}

/// Any JSON value: an object decodes as `T`; any other value is skipped.
#[derive(Clone, Debug, PartialEq)]
pub enum ObjectOr<T> {
    /// The value was an object.
    Object(T),
    /// The value was not an object.
    Other,
}

impl<T> ObjectOr<T> {
    /// The decoded object, when the value was one.
    pub fn into_object(self) -> Option<T> {
        match self {
            Self::Object(value) => Some(value),
            Self::Other => None,
        }
    }

    /// The decoded object, when the value was one.
    pub fn as_object(&self) -> Option<&T> {
        match self {
            Self::Object(value) => Some(value),
            Self::Other => None,
        }
    }
}

macro_rules! skip_scalars {
    ($other:expr) => {
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok($other)
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok($other)
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok($other)
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok($other)
        }
        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok($other)
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok($other)
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok($other)
        }
    };
}

struct ArrayOrVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for ArrayOrVisitor<T> {
    type Value = ArrayOr<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    skip_scalars!(ArrayOr::Other);

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(ArrayOr::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(ArrayOr::Other)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ArrayOr<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ArrayOrVisitor(PhantomData))
    }
}

struct ObjectOrVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectOrVisitor<T> {
    type Value = ObjectOr<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    skip_scalars!(ObjectOr::Other);

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(ObjectOr::Other)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        T::deserialize(de::value::MapAccessDeserializer::new(map)).map(ObjectOr::Object)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ObjectOr<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ObjectOrVisitor(PhantomData))
    }
}

/// Any JSON value: an array's elements decode as `T`, an object decodes as
/// `O`, and any other value is skipped.
#[derive(Clone, Debug, PartialEq)]
pub enum ArrayOrObject<T, O> {
    /// The value was an array.
    Array(Vec<T>),
    /// The value was an object.
    Object(O),
    /// The value was neither.
    Other,
}

struct ArrayOrObjectVisitor<T, O>(PhantomData<(T, O)>);

impl<'de, T: Deserialize<'de>, O: Deserialize<'de>> Visitor<'de> for ArrayOrObjectVisitor<T, O> {
    type Value = ArrayOrObject<T, O>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    skip_scalars!(ArrayOrObject::Other);

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(ArrayOrObject::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        O::deserialize(de::value::MapAccessDeserializer::new(map)).map(ArrayOrObject::Object)
    }
}

impl<'de, T: Deserialize<'de>, O: Deserialize<'de>> Deserialize<'de> for ArrayOrObject<T, O> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ArrayOrObjectVisitor(PhantomData))
    }
}
