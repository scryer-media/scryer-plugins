//! Members of loosely typed third-party objects, read in the decode pass.
//!
//! Some APIs send any JSON kind for a member and spell members two ways.
//! Plugins that read such objects member by member declare them with
//! [`loose_object!`](crate::json::loose_object), whose fields hold the members it
//! names: a repeated member keeps its last value, as a `serde_json` object
//! did, and every other member is skipped without being built.
//!
//! [`Loose`] holds one member: a scalar as it was sent (numbers as
//! `serde_json::Number`, so they print exactly as a `serde_json::Value` did),
//! or only the kind of an array or object.

use std::borrow::Cow;
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;

use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

#[doc(hidden)]
pub use serde as __serde;

/// One member value of a loosely typed object.
#[derive(Clone, Debug, PartialEq)]
pub enum Loose<'a> {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A number, held the way `serde_json::Value` held it.
    Number(serde_json::Number),
    /// A string, borrowed from the input unless it had escapes.
    Str(Cow<'a, str>),
    /// An array; only whether it was empty is kept.
    Array {
        /// Whether the array had no elements.
        empty: bool,
    },
    /// An object; its members are skipped.
    Object,
}

impl<'a> Loose<'a> {
    /// The string, for [`Loose::Str`].
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(text) => Some(text),
            Self::Null | Self::Bool(_) | Self::Number(_) | Self::Array { .. } | Self::Object => {
                None
            }
        }
    }

    /// The number, for [`Loose::Number`].
    pub fn as_number(&self) -> Option<&serde_json::Number> {
        match self {
            Self::Number(number) => Some(number),
            Self::Null | Self::Bool(_) | Self::Str(_) | Self::Array { .. } | Self::Object => None,
        }
    }

    /// The flag, for [`Loose::Bool`].
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(flag) => Some(*flag),
            Self::Null | Self::Number(_) | Self::Str(_) | Self::Array { .. } | Self::Object => None,
        }
    }

    /// Whether the value was `null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

impl Loose<'_> {
    /// The value without a borrow from the input.
    pub fn into_owned(self) -> Loose<'static> {
        match self {
            Self::Null => Loose::Null,
            Self::Bool(flag) => Loose::Bool(flag),
            Self::Number(number) => Loose::Number(number),
            Self::Str(text) => Loose::Str(Cow::Owned(text.into_owned())),
            Self::Array { empty } => Loose::Array { empty },
            Self::Object => Loose::Object,
        }
    }
}

/// [`Loose`] for a value that outlives the answer it was read from.
#[derive(Clone, Debug, PartialEq)]
pub struct LooseOwned(pub Loose<'static>);

impl Default for LooseOwned {
    /// `null`, for an absent member.
    fn default() -> Self {
        Self(Loose::Null)
    }
}

impl Deref for LooseOwned {
    type Target = Loose<'static>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'de> Deserialize<'de> for LooseOwned {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Loose::deserialize(deserializer).map(|value| Self(value.into_owned()))
    }
}

struct LooseVisitor;

impl<'de> Visitor<'de> for LooseVisitor {
    type Value = Loose<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Loose::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Loose::Number(value.into()))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Loose::Number(value.into()))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
        // The parser refuses non-finite numbers, so this is always `Some`.
        Ok(serde_json::Number::from_f64(value).map_or(Loose::Null, Loose::Number))
    }

    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Self::Value, E> {
        Ok(Loose::Str(Cow::Borrowed(value)))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Loose::Str(Cow::Owned(value.to_owned())))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(Loose::Str(Cow::Owned(value)))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Loose::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Loose::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut empty = true;
        while seq.next_element::<IgnoredAny>()?.is_some() {
            empty = false;
        }
        Ok(Loose::Array { empty })
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Loose::Object)
    }
}

impl<'de: 'a, 'a> Deserialize<'de> for Loose<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(LooseVisitor)
    }
}

/// A member name, borrowed from the input unless it had escapes.
#[doc(hidden)]
pub struct Key<'a>(Cow<'a, str>);

impl Key<'_> {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

struct KeyVisitor;

impl<'de> Visitor<'de> for KeyVisitor {
    type Value = Key<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a member name")
    }

    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Self::Value, E> {
        Ok(Key(Cow::Borrowed(value)))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Key(Cow::Owned(value.to_owned())))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(Key(Cow::Owned(value)))
    }
}

impl<'de> Deserialize<'de> for Key<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(KeyVisitor)
    }
}

/// Marks a decode as that of a loose object's member, for the crate's own
/// deserializer; any other deserializer passes it through.
pub(crate) const MEMBER: &str = "$scryer_plugin_pdk::json::loose::Member";

/// One value of a loose object's member.
#[doc(hidden)]
pub enum Member<T> {
    /// The value fits the member.
    Read(T),
    /// The value does not fit. The decode fails unless a later value of the
    /// member replaces it.
    Unreadable,
}

struct MemberVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for MemberVisitor<T> {
    type Value = Member<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a member value")
    }

    /// The parser is at the value and cannot go on from inside it, so one that
    /// does not fit fails the decode.
    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        T::deserialize(deserializer).map(Member::Read)
    }

    /// The value was delimited, so the decode goes on whether or not it fits.
    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        Ok(T::deserialize(deserializer).map_or(Member::Unreadable, Member::Read))
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Member<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_newtype_struct(MEMBER, MemberVisitor(PhantomData))
    }
}

/// The members whose last value so far does not fit; at most one entry per
/// field, and none unless a value was refused.
#[doc(hidden)]
#[derive(Default)]
pub struct UnreadableMembers(Vec<&'static str>);

impl UnreadableMembers {
    /// Takes the newest value of `key`, which replaces any before it.
    pub fn settle<T>(&mut self, key: &'static str, value: Member<T>) -> Option<T> {
        if !self.0.is_empty() {
            self.0.retain(|unreadable| *unreadable != key);
        }
        match value {
            Member::Read(value) => Some(value),
            Member::Unreadable => {
                self.0.push(key);
                None
            }
        }
    }

    /// Fails when a member's last value did not fit.
    pub fn finish<E: de::Error>(self) -> Result<(), E> {
        match self.0.first() {
            Some(key) => Err(E::custom(format_args!(
                "the last value of member `{key}` does not fit its type"
            ))),
            None => Ok(()),
        }
    }
}

/// Declares a struct read from a JSON object member by member.
///
/// Each field names the member it holds and is an `Option`: `None` when the
/// member is absent, the decoded value when present. A `null` member is
/// present and decoded as the field's type, unless the member is marked
/// `| null`, which stores `None` for it as a derived `Option` field does.
/// A repeated member keeps its last value, as a `serde_json` object did;
/// members not named are skipped.
///
/// Only the last value has to fit the field's type. A value that does not fit
/// ends the pass, because the parser cannot go on from inside it; the answer
/// is then read once more, looking for a later value that replaces it. An
/// answer whose values all fit is read once.
///
/// An array is read by position, as a derived struct reads one: the elements
/// fill the fields in the order they are declared, and fields past the end
/// stay `None`. So `[]`, which PHP writes for an object without members, is
/// the struct with every field `None`. An element of the wrong type, or more
/// elements than fields, fails the decode with a data error, as does any
/// other JSON value. Wrap the struct in
/// [`ObjectOr`](crate::json::shape::ObjectOr) to skip everything but objects.
///
/// ```
/// use scryer_plugin_pdk::json::loose::Loose;
///
/// scryer_plugin_pdk::json::loose_object! {
///     struct Row<'a> {
///         id: Loose<'a> = "Id",
///         id_lower: Loose<'a> = "id",
///         size: u64 = "size" | null,
///     }
/// }
///
/// let row: Row<'_> =
///     scryer_plugin_pdk::json::from_str(r#"{"Id":1,"Id":"2","size":null}"#).unwrap();
/// assert_eq!(row.id.unwrap().as_str(), Some("2"));
/// assert!(row.id_lower.is_none());
/// assert!(row.size.is_none());
///
/// let empty: Row<'_> = scryer_plugin_pdk::json::from_str("[]").unwrap();
/// assert!(empty.id.is_none());
/// ```
#[macro_export]
macro_rules! loose_object {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident<$lt:lifetime> {
            $( $(#[$fmeta:meta])* $field:ident : $ty:ty = $key:literal $(| $null:ident)? ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Default)]
        $vis struct $name<$lt> {
            $( $(#[$fmeta])* $field: ::core::option::Option<$ty>, )*
            #[allow(dead_code)]
            __borrow: ::core::marker::PhantomData<&$lt str>,
        }

        impl<'__de: $lt, $lt> $crate::json::loose::__serde::Deserialize<'__de> for $name<$lt> {
            fn deserialize<D>(deserializer: D) -> ::core::result::Result<Self, D::Error>
            where
                D: $crate::json::loose::__serde::Deserializer<'__de>,
            {
                struct ObjectVisitor<$lt>(::core::marker::PhantomData<&$lt str>);

                impl<'__de: $lt, $lt> $crate::json::loose::__serde::de::Visitor<'__de> for ObjectVisitor<$lt> {
                    type Value = $name<$lt>;

                    fn expecting(
                        &self,
                        formatter: &mut ::core::fmt::Formatter<'_>,
                    ) -> ::core::fmt::Result {
                        formatter.write_str("a JSON object")
                    }

                    fn visit_map<A>(self, mut map: A) -> ::core::result::Result<Self::Value, A::Error>
                    where
                        A: $crate::json::loose::__serde::de::MapAccess<'__de>,
                    {
                        let mut object = $name::default();
                        let mut unreadable = $crate::json::loose::UnreadableMembers::default();
                        while let ::core::option::Option::Some(key) =
                            map.next_key::<$crate::json::loose::Key<'__de>>()?
                        {
                            $(
                                if key.as_str() == $key {
                                    object.$field =
                                        $crate::__loose_member!(map, unreadable, $key, $ty $(, $null)?);
                                    continue;
                                }
                            )*
                            map.next_value::<$crate::json::loose::__serde::de::IgnoredAny>()?;
                        }
                        unreadable.finish()?;
                        ::core::result::Result::Ok(object)
                    }

                    fn visit_seq<A>(self, mut seq: A) -> ::core::result::Result<Self::Value, A::Error>
                    where
                        A: $crate::json::loose::__serde::de::SeqAccess<'__de>,
                    {
                        let mut object = $name::default();
                        let mut fields = 0_usize;
                        $(
                            object.$field = $crate::__loose_element!(seq, $ty $(, $null)?);
                            fields += 1;
                        )*
                        let mut extra = 0_usize;
                        while seq
                            .next_element::<$crate::json::loose::__serde::de::IgnoredAny>()?
                            .is_some()
                        {
                            extra += 1;
                        }
                        if extra > 0 {
                            return ::core::result::Result::Err(
                                $crate::json::loose::__serde::de::Error::invalid_length(
                                    fields + extra,
                                    &self,
                                ),
                            );
                        }
                        ::core::result::Result::Ok(object)
                    }
                }

                deserializer.deserialize_struct(
                    ::core::stringify!($name),
                    &[$($key),*],
                    ObjectVisitor(::core::marker::PhantomData),
                )
            }
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __loose_member {
    ($map:ident, $unreadable:ident, $key:literal, $ty:ty) => {
        $unreadable.settle($key, $map.next_value::<$crate::json::loose::Member<$ty>>()?)
    };
    ($map:ident, $unreadable:ident, $key:literal, $ty:ty, null) => {
        $unreadable
            .settle(
                $key,
                $map.next_value::<$crate::json::loose::Member<::core::option::Option<$ty>>>()?,
            )
            .flatten()
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __loose_element {
    ($seq:ident, $ty:ty) => {
        $seq.next_element::<$ty>()?
    };
    ($seq:ident, $ty:ty, null) => {
        $seq.next_element::<::core::option::Option<$ty>>()?
            .flatten()
    };
}
