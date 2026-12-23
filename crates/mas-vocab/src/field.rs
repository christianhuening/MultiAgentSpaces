//! Conversion between Rust types and matchable field values.

use std::collections::{BTreeMap, BTreeSet};

use mas_core::{Constraint, Value};
use mas_trust::{Digest, OnOff, OracleClass, Phase, TaskRole, TestResult};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::ident::NONE;
use crate::{CommitId, KitSelector, VocabError};

/// A type that can stand in a matchable field.
pub trait Field: Sized {
    /// The field value, or why there is none.
    fn to_value(&self) -> Result<Value, String>;
    /// Reads a field value back.
    fn from_value(value: &Value) -> Result<Self, String>;
}

/// The string an enum serialises to.
pub(crate) fn enum_str<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        // Not reachable: only called for enums without data.
        _ => String::new(),
    }
}

fn str_of(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .ok_or_else(|| format!("{value} is not a string"))
}

impl Field for String {
    fn to_value(&self) -> Result<Value, String> {
        Ok(Value::from(self))
    }
    fn from_value(value: &Value) -> Result<Self, String> {
        str_of(value).map(str::to_owned)
    }
}

impl Field for bool {
    fn to_value(&self) -> Result<Value, String> {
        Ok(Value::Bool(*self))
    }
    fn from_value(value: &Value) -> Result<Self, String> {
        value
            .as_bool()
            .ok_or_else(|| format!("{value} is not a boolean"))
    }
}

macro_rules! int_field {
    ($($t:ty),*) => {$(
        impl Field for $t {
            fn to_value(&self) -> Result<Value, String> {
                i64::try_from(*self)
                    .map(Value::Int)
                    .map_err(|_| format!("{self} does not fit a field"))
            }
            fn from_value(value: &Value) -> Result<Self, String> {
                let i = value.as_int().ok_or_else(|| format!("{value:?} is not an integer"))?;
                <$t>::try_from(i).map_err(|_| format!("{i} is out of range"))
            }
        }
    )*};
}
int_field!(u32, u64);

macro_rules! str_field {
    ($($t:ty),*) => {$(
        impl Field for $t {
            fn to_value(&self) -> Result<Value, String> {
                Ok(Value::Str(self.to_string()))
            }
            fn from_value(value: &Value) -> Result<Self, String> {
                str_of(value)?.parse().map_err(|e| format!("{e}"))
            }
        }
    )*};
}
str_field!(Digest, CommitId, KitSelector);

pub(crate) fn parse_enum<T: DeserializeOwned>(value: &Value) -> Result<T, String> {
    let s = serde_json::Value::String(str_of(value)?.to_owned());
    serde_json::from_value(s).map_err(|e| e.to_string())
}

macro_rules! enum_field {
    ($($t:ty),*) => {$(
        impl $crate::Field for $t {
            fn to_value(&self) -> Result<mas_core::Value, String> {
                Ok(mas_core::Value::Str($crate::field::enum_str(self)))
            }
            fn from_value(value: &mas_core::Value) -> Result<Self, String> {
                $crate::field::parse_enum(value)
            }
        }
    )*};
}
pub(crate) use enum_field;
enum_field!(Phase, OracleClass, OnOff, TaskRole, TestResult);

/// `None` is written as the literal `none`.
impl<T: Field> Field for Option<T> {
    fn to_value(&self) -> Result<Value, String> {
        match self {
            None => Ok(Value::from(NONE)),
            Some(v) => match v.to_value()? {
                Value::Str(s) if s == NONE => Err("\"none\" stands for an absent value".into()),
                v => Ok(v),
            },
        }
    }
    fn from_value(value: &Value) -> Result<Self, String> {
        if value.as_str() == Some(NONE) {
            Ok(None)
        } else {
            T::from_value(value).map(Some)
        }
    }
}

/// What a typed template accepts for a field of type `T`: a value, meaning equality; an
/// array of values, meaning any of them; or a [`Constraint`] for everything else.
pub trait FieldArg<T> {
    /// The constraint this stands for.
    fn into_constraint(self) -> Constraint;
}

/// A value no field can hold matches nothing.
fn equal<T: Field>(v: &T) -> Constraint {
    v.to_value()
        .map_or_else(|_| Constraint::In(Vec::new()), Constraint::Eq)
}

impl<T: Field> FieldArg<T> for T {
    fn into_constraint(self) -> Constraint {
        equal(&self)
    }
}
impl<T: Field> FieldArg<T> for &T {
    fn into_constraint(self) -> Constraint {
        equal(self)
    }
}
impl<T: Field, const N: usize> FieldArg<T> for [T; N] {
    fn into_constraint(self) -> Constraint {
        Constraint::In(self.iter().filter_map(|v| v.to_value().ok()).collect())
    }
}
impl<T: Field> FieldArg<T> for Constraint {
    fn into_constraint(self) -> Constraint {
        self
    }
}
impl FieldArg<String> for &str {
    fn into_constraint(self) -> Constraint {
        Constraint::from(self)
    }
}
impl<const N: usize> FieldArg<String> for [&str; N] {
    fn into_constraint(self) -> Constraint {
        Constraint::In(self.into_iter().map(Value::from).collect())
    }
}
impl FieldArg<Option<String>> for &str {
    fn into_constraint(self) -> Constraint {
        Constraint::from(self)
    }
}

/// Reads the fields of a tuple of a known kind, with errors that name the field.
#[derive(Debug)]
pub struct FieldReader<'a> {
    kind: &'static str,
    fields: &'a BTreeMap<String, Value>,
    seen: BTreeSet<&'static str>,
}

impl<'a> FieldReader<'a> {
    /// A reader over `fields`.
    pub fn new(kind: &'static str, fields: &'a BTreeMap<String, Value>) -> Self {
        FieldReader {
            kind,
            fields,
            seen: BTreeSet::new(),
        }
    }

    /// Reads a mandatory field.
    pub fn get<T: Field>(&mut self, field: &'static str) -> Result<T, VocabError> {
        self.seen.insert(field);
        let value = self.fields.get(field).ok_or(VocabError::MissingField {
            kind: self.kind,
            field,
        })?;
        T::from_value(value).map_err(|why| VocabError::field(self.kind, field, why))
    }

    /// Refuses fields nobody asked for.
    pub fn finish(self) -> Result<(), VocabError> {
        match self.fields.keys().find(|k| !self.seen.contains(k.as_str())) {
            Some(field) => Err(VocabError::UnknownField {
                kind: self.kind,
                field: field.clone(),
            }),
            None => Ok(()),
        }
    }
}
