use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};

use crate::value::int_from_u64;
use crate::{Stored, Value};

/// Variable assignments accumulated while the guards of a step are matched.
pub type Bindings = BTreeMap<String, Value>;

/// Inclusive integer bounds; an omitted bound is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Range {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
}

/// A constraint on one field or envelope attribute.
///
/// Every constraint except [`Constraint::Missing`] requires the field to be present;
/// in particular `Ne` does not match a tuple that lacks the field.
///
/// JSON: a bare scalar is `Eq`; every other form is an object with a single key:
/// `{"ne": v}`, `{"in": [..]}`, `{"prefix": "s"}`, `{"range": {"min": 0, "max": 3}}`,
/// `{"exists": true}`, `{"missing": true}`, `{"var": "x"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Constraint {
    Eq(Value),
    Ne(Value),
    In(Vec<Value>),
    /// The value is a string with this prefix.
    Prefix(String),
    /// The value is an integer within the bounds.
    Range(Range),
    Exists,
    Missing,
    /// Binds the variable on first use, compares on every later use.
    Var(String),
}

impl<V: Into<Value>> From<V> for Constraint {
    fn from(v: V) -> Self {
        Constraint::Eq(v.into())
    }
}

impl Constraint {
    /// Tests `actual`. Variables are looked up in `outer`, then in `new`; an unbound
    /// variable is bound by appending to `new`.
    fn check(
        &self,
        actual: Option<&Value>,
        outer: &Bindings,
        new: &mut Vec<(String, Value)>,
    ) -> bool {
        let Some(actual) = actual else {
            return matches!(self, Constraint::Missing);
        };
        match self {
            Constraint::Eq(v) => actual == v,
            Constraint::Ne(v) => actual != v,
            Constraint::In(vs) => vs.contains(actual),
            Constraint::Prefix(p) => actual.as_str().is_some_and(|s| s.starts_with(p)),
            Constraint::Range(r) => actual
                .as_int()
                .is_some_and(|i| r.min.unwrap_or(i64::MIN) <= i && i <= r.max.unwrap_or(i64::MAX)),
            Constraint::Exists => true,
            Constraint::Missing => false,
            Constraint::Var(name) => {
                let bound = outer
                    .get(name)
                    .or_else(|| new.iter().find(|(n, _)| n == name).map(|(_, v)| v));
                match bound {
                    Some(v) => v == actual,
                    None => {
                        new.push((name.clone(), actual.clone()));
                        true
                    }
                }
            }
        }
    }
}

impl Serialize for Constraint {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        fn single<S: Serializer, T: Serialize + ?Sized>(
            s: S,
            key: &str,
            value: &T,
        ) -> Result<S::Ok, S::Error> {
            let mut map = s.serialize_map(Some(1))?;
            map.serialize_entry(key, value)?;
            map.end()
        }
        match self {
            Constraint::Eq(v) => v.serialize(s),
            Constraint::Ne(v) => single(s, "ne", v),
            Constraint::In(vs) => single(s, "in", vs),
            Constraint::Prefix(p) => single(s, "prefix", p),
            Constraint::Range(r) => single(s, "range", r),
            Constraint::Exists => single(s, "exists", &true),
            Constraint::Missing => single(s, "missing", &true),
            Constraint::Var(name) => single(s, "var", name),
        }
    }
}

struct ConstraintVisitor;

impl<'de> Visitor<'de> for ConstraintVisitor {
    type Value = Constraint;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "a boolean, integer or string, or an object with one of the keys \
             ne, in, prefix, range, exists, missing, var",
        )
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Constraint, E> {
        Ok(Constraint::Eq(Value::Bool(v)))
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Constraint, E> {
        Ok(Constraint::Eq(Value::Int(v)))
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Constraint, E> {
        int_from_u64(v).map(Constraint::Eq)
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<Constraint, E> {
        Ok(Constraint::Eq(Value::Str(v.to_owned())))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Constraint, A::Error> {
        const KEYS: &[&str] = &["ne", "in", "prefix", "range", "exists", "missing", "var"];
        fn only_true<'de, A: MapAccess<'de>>(
            map: &mut A,
            key: &str,
            c: Constraint,
        ) -> Result<Constraint, A::Error> {
            if map.next_value::<bool>()? {
                Ok(c)
            } else {
                Err(de::Error::custom(format!(
                    "\"{key}\" only accepts true; use \"exists\" and \"missing\" as opposites"
                )))
            }
        }
        let key: String = map
            .next_key()?
            .ok_or_else(|| de::Error::custom("a constraint object needs exactly one key"))?;
        let constraint = match key.as_str() {
            "ne" => Constraint::Ne(map.next_value()?),
            "in" => Constraint::In(map.next_value()?),
            "prefix" => Constraint::Prefix(map.next_value()?),
            "range" => Constraint::Range(map.next_value()?),
            "exists" => only_true(&mut map, "exists", Constraint::Exists)?,
            "missing" => only_true(&mut map, "missing", Constraint::Missing)?,
            "var" => Constraint::Var(map.next_value()?),
            other => return Err(de::Error::unknown_field(other, KEYS)),
        };
        if map.next_key::<String>()?.is_some() {
            return Err(de::Error::custom(
                "a constraint object needs exactly one key",
            ));
        }
        Ok(constraint)
    }
}

impl<'de> Deserialize<'de> for Constraint {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(ConstraintVisitor)
    }
}

/// The envelope attributes a template may constrain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MetaKey {
    Id,
    Author,
    Owner,
    Role,
    Provider,
    Model,
    Attempt,
    Leased,
    Dead,
}

impl MetaKey {
    fn read(self, stored: &Stored) -> Option<Value> {
        let e = &stored.envelope;
        let opt = |s: &Option<String>| s.as_ref().map(Value::from);
        match self {
            MetaKey::Id => i64::try_from(e.id).ok().map(Value::Int),
            MetaKey::Author => Some(Value::from(&e.author)),
            MetaKey::Owner => opt(&e.owner),
            MetaKey::Role => Some(Value::from(&e.role)),
            MetaKey::Provider => opt(&e.provider),
            MetaKey::Model => opt(&e.model),
            MetaKey::Attempt => Some(Value::from(e.attempt)),
            MetaKey::Leased => Some(Value::Bool(e.lease.is_some())),
            MetaKey::Dead => Some(Value::Bool(e.dead)),
        }
    }
}

/// Selects tuples of one space and kind. Fields the template does not name are
/// unconstrained (open matching).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    pub space: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, Constraint>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<MetaKey, Constraint>,
}

impl Template {
    /// Matches every tuple of the given space and kind.
    pub fn new(space: impl Into<String>, kind: impl Into<String>) -> Self {
        Template {
            space: space.into(),
            kind: kind.into(),
            fields: BTreeMap::new(),
            meta: BTreeMap::new(),
        }
    }

    /// Constrains a field. A plain value means equality.
    pub fn field(mut self, name: impl Into<String>, c: impl Into<Constraint>) -> Self {
        self.fields.insert(name.into(), c.into());
        self
    }

    /// The field equals `v`.
    pub fn eq(self, name: impl Into<String>, v: impl Into<Value>) -> Self {
        self.with(name, Constraint::Eq(v.into()))
    }

    /// The field is present and differs from `v`.
    pub fn ne(self, name: impl Into<String>, v: impl Into<Value>) -> Self {
        self.with(name, Constraint::Ne(v.into()))
    }

    /// The field is one of `vs`.
    pub fn one_of<V: Into<Value>>(
        self,
        name: impl Into<String>,
        vs: impl IntoIterator<Item = V>,
    ) -> Self {
        self.with(
            name,
            Constraint::In(vs.into_iter().map(Into::into).collect()),
        )
    }

    /// The field is a string starting with `p`.
    pub fn prefix(self, name: impl Into<String>, p: impl Into<String>) -> Self {
        self.with(name, Constraint::Prefix(p.into()))
    }

    /// The field is an integer within the inclusive bounds.
    pub fn range(self, name: impl Into<String>, min: Option<i64>, max: Option<i64>) -> Self {
        self.with(name, Constraint::Range(Range { min, max }))
    }

    /// The field is present.
    pub fn exists(self, name: impl Into<String>) -> Self {
        self.with(name, Constraint::Exists)
    }

    /// The field is not present.
    pub fn missing(self, name: impl Into<String>) -> Self {
        self.with(name, Constraint::Missing)
    }

    /// The field binds, or equals, the variable `var`.
    pub fn var(self, name: impl Into<String>, var: impl Into<String>) -> Self {
        self.with(name, Constraint::Var(var.into()))
    }

    fn with(mut self, name: impl Into<String>, c: Constraint) -> Self {
        self.fields.insert(name.into(), c);
        self
    }

    /// Constrains an envelope attribute.
    pub fn meta(mut self, key: MetaKey, c: impl Into<Constraint>) -> Self {
        self.meta.insert(key, c.into());
        self
    }

    /// Selects one tuple by id.
    pub fn id(self, id: u64) -> Self {
        // An id beyond i64 cannot exist; -1 keeps the template unsatisfiable.
        self.meta(MetaKey::Id, i64::try_from(id).unwrap_or(-1))
    }

    /// Selects dead-lettered (`true`) or only living (`false`) tuples.
    pub fn dead(self, dead: bool) -> Self {
        self.meta(MetaKey::Dead, dead)
    }

    /// Selects leased or unleased tuples.
    pub fn leased(self, leased: bool) -> Self {
        self.meta(MetaKey::Leased, leased)
    }

    /// Whether the template says anything about dead tuples. If it does not, reads
    /// skip them.
    pub fn mentions_dead(&self) -> bool {
        self.meta.contains_key(&MetaKey::Dead)
    }

    /// The names of the variables used by this template.
    pub fn vars(&self) -> impl Iterator<Item = &str> {
        self.fields
            .values()
            .chain(self.meta.values())
            .filter_map(|c| match c {
                Constraint::Var(name) => Some(name.as_str()),
                _ => None,
            })
    }

    /// Whether the tuple matches on its own, with no variable bound beforehand.
    pub fn matches(&self, stored: &Stored) -> bool {
        self.additions(stored, &Bindings::new()).is_some()
    }

    /// Matches under existing bindings. On success returns those bindings extended by
    /// the variables this template bound.
    pub fn match_with(&self, stored: &Stored, bindings: &Bindings) -> Option<Bindings> {
        let new = self.additions(stored, bindings)?;
        let mut all = bindings.clone();
        all.extend(new);
        Some(all)
    }

    fn additions(&self, stored: &Stored, outer: &Bindings) -> Option<Vec<(String, Value)>> {
        let t = &stored.tuple;
        if t.kind != self.kind || t.space != self.space {
            return None;
        }
        let mut new = Vec::new();
        for (name, c) in &self.fields {
            if !c.check(t.fields.get(name), outer, &mut new) {
                return None;
            }
        }
        for (key, c) in &self.meta {
            if !c.check(key.read(stored).as_ref(), outer, &mut new) {
                return None;
            }
        }
        Some(new)
    }
}
