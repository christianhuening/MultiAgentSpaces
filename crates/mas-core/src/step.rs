use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};

use crate::value::int_from_u64;
use crate::{Bindings, Result, SpaceError, Template, Tuple, Value};

/// A field value in a tuple expression: a literal, or a variable bound by a guard.
/// JSON: a bare scalar, or `{"$var": "x"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Lit(Value),
    Var(String),
}

impl<V: Into<Value>> From<V> for Expr {
    fn from(v: V) -> Self {
        Expr::Lit(v.into())
    }
}

impl Serialize for Expr {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Expr::Lit(v) => v.serialize(s),
            Expr::Var(name) => {
                let mut map = s.serialize_map(Some(1))?;
                map.serialize_entry("$var", name)?;
                map.end()
            }
        }
    }
}

struct ExprVisitor;

impl<'de> Visitor<'de> for ExprVisitor {
    type Value = Expr;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a boolean, an integer, a string or {\"$var\": \"name\"}")
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> std::result::Result<Expr, E> {
        Ok(Expr::Lit(Value::Bool(v)))
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Expr, E> {
        Ok(Expr::Lit(Value::Int(v)))
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Expr, E> {
        int_from_u64(v).map(Expr::Lit)
    }
    fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Expr, E> {
        Ok(Expr::Lit(Value::Str(v.to_owned())))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Expr, A::Error> {
        match map.next_key::<String>()?.as_deref() {
            Some("$var") => {}
            Some(other) => return Err(de::Error::unknown_field(other, &["$var"])),
            None => return Err(de::Error::missing_field("$var")),
        }
        let name = map.next_value()?;
        if map.next_key::<String>()?.is_some() {
            return Err(de::Error::custom("a variable reference has only one key"));
        }
        Ok(Expr::Var(name))
    }
}

impl<'de> Deserialize<'de> for Expr {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_any(ExprVisitor)
    }
}

/// A tuple whose field values may refer to variables. The payload is taken literally:
/// it is opaque and never substituted into.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TupleExpr {
    pub space: String,
    pub kind: String,
    #[serde(default)]
    pub fields: BTreeMap<String, Expr>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub payload: serde_json::Value,
}

impl TupleExpr {
    /// An expression with no fields and a null payload.
    pub fn new(space: impl Into<String>, kind: impl Into<String>) -> Self {
        Tuple::new(space, kind).into()
    }

    /// Sets a field to a literal, or to an [`Expr`].
    pub fn field(mut self, name: impl Into<String>, v: impl Into<Expr>) -> Self {
        self.fields.insert(name.into(), v.into());
        self
    }

    /// Sets a field to the value of a variable.
    pub fn var(mut self, name: impl Into<String>, var: impl Into<String>) -> Self {
        self.fields.insert(name.into(), Expr::Var(var.into()));
        self
    }

    /// Sets the payload.
    pub fn payload(mut self, payload: impl Into<serde_json::Value>) -> Self {
        self.payload = payload.into();
        self
    }

    /// Substitutes variables. Fails if one is unbound.
    pub fn eval(&self, bindings: &Bindings) -> Result<Tuple> {
        let mut fields = BTreeMap::new();
        for (name, expr) in &self.fields {
            let value = match expr {
                Expr::Lit(v) => v,
                Expr::Var(var) => bindings
                    .get(var)
                    .ok_or_else(|| SpaceError::invalid(format!("unbound variable \"{var}\"")))?,
            };
            fields.insert(name.clone(), value.clone());
        }
        Ok(Tuple {
            space: self.space.clone(),
            kind: self.kind.clone(),
            fields,
            payload: self.payload.clone(),
        })
    }
}

impl From<Tuple> for TupleExpr {
    fn from(t: Tuple) -> Self {
        TupleExpr {
            space: t.space,
            kind: t.kind,
            fields: t
                .fields
                .into_iter()
                .map(|(k, v)| (k, Expr::Lit(v)))
                .collect(),
            payload: t.payload,
        }
    }
}

/// Options of an `out`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OutOpts {
    /// Unique among living tuples of the same space and kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dedup: Option<String>,
    /// Time to live in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    /// Lease expiries before the tuple is dead-lettered; at least 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<String>,
    /// Idempotency key, scoped to the principal. Not allowed on an `out` inside a
    /// step: the step has its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idem: Option<String>,
}

impl OutOpts {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the dedup key.
    pub fn dedup(mut self, key: impl Into<String>) -> Self {
        self.dedup = Some(key.into());
        self
    }

    /// Sets the time to live.
    pub fn ttl(mut self, ttl: Duration) -> Self {
        self.ttl_ms = Some(u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX));
        self
    }

    /// Sets the number of attempts.
    pub fn max_attempts(mut self, n: u32) -> Self {
        self.max_attempts = Some(n);
        self
    }

    /// Sets the trace id.
    pub fn trace(mut self, trace: impl Into<String>) -> Self {
        self.trace = Some(trace.into());
        self
    }

    /// Sets the idempotency key.
    pub fn idem(mut self, key: impl Into<String>) -> Self {
        self.idem = Some(key.into());
        self
    }
}

/// A condition of a step. All guards are evaluated against the state before the step,
/// at one instant; a tuple about to be consumed still counts for `absent` and `read`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Guard {
    /// Consume one unleased, living match that is past its backoff.
    Take(Template),
    /// Require one match without consuming it.
    Read(Template),
    /// Require that no living tuple matches, leased or not. A variable not bound by an
    /// earlier guard stands for any value and stays unbound.
    Absent(Template),
    /// Consume a tuple the caller holds the lease on.
    Consume { id: u64, fence: u64 },
    /// Require that the caller still holds the lease.
    Holds { id: u64, fence: u64 },
}

/// An effect of a step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Out {
        tuple: TupleExpr,
        #[serde(default)]
        opts: OutOpts,
    },
}

/// The atomic multi-tuple operation: when every guard holds, apply every op.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Step {
    pub guards: Vec<Guard>,
    pub ops: Vec<Op>,
    /// Idempotency key, scoped to the principal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idem: Option<String>,
}

impl Step {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a guard.
    pub fn guard(mut self, guard: Guard) -> Self {
        self.guards.push(guard);
        self
    }

    /// Appends a `take` guard.
    pub fn take(self, t: Template) -> Self {
        self.guard(Guard::Take(t))
    }

    /// Appends a `read` guard.
    pub fn read(self, t: Template) -> Self {
        self.guard(Guard::Read(t))
    }

    /// Appends an `absent` guard.
    pub fn absent(self, t: Template) -> Self {
        self.guard(Guard::Absent(t))
    }

    /// Appends a `consume` guard.
    pub fn consume(self, id: u64, fence: u64) -> Self {
        self.guard(Guard::Consume { id, fence })
    }

    /// Appends a `holds` guard.
    pub fn holds(self, id: u64, fence: u64) -> Self {
        self.guard(Guard::Holds { id, fence })
    }

    /// Appends an `out` with default options.
    pub fn out(self, tuple: impl Into<TupleExpr>) -> Self {
        self.out_with(tuple, OutOpts::default())
    }

    /// Appends an `out`.
    pub fn out_with(mut self, tuple: impl Into<TupleExpr>, opts: OutOpts) -> Self {
        self.ops.push(Op::Out {
            tuple: tuple.into(),
            opts,
        });
        self
    }

    /// Sets the idempotency key.
    pub fn idem(mut self, key: impl Into<String>) -> Self {
        self.idem = Some(key.into());
        self
    }

    /// Checks what can be checked without looking at the space: the step does
    /// something, every variable an op uses is bound by a `take` or `read`, no lease is
    /// consumed twice and no op carries an idempotency key of its own.
    pub fn validate(&self) -> Result<()> {
        if self.guards.is_empty() && self.ops.is_empty() {
            return Err(SpaceError::invalid("a step needs a guard or an op"));
        }
        let mut bound = BTreeSet::new();
        let mut consumed = BTreeSet::new();
        for guard in &self.guards {
            match guard {
                Guard::Take(t) | Guard::Read(t) => bound.extend(t.vars()),
                Guard::Consume { id, .. } => {
                    if !consumed.insert(*id) {
                        return Err(SpaceError::invalid(format!(
                            "tuple {id} is consumed twice in one step"
                        )));
                    }
                }
                Guard::Absent(_) | Guard::Holds { .. } => {}
            }
        }
        for Op::Out { tuple, opts } in &self.ops {
            if opts.idem.is_some() {
                return Err(SpaceError::invalid(
                    "the idempotency key belongs on the step, not on an out inside it",
                ));
            }
            for expr in tuple.fields.values() {
                if let Expr::Var(name) = expr {
                    if !bound.contains(name.as_str()) {
                        return Err(SpaceError::invalid(format!(
                            "variable \"{name}\" is not bound by a take or read guard"
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}
