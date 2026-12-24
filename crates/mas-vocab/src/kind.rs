//! The [`Kind`] trait and typed operations on a space.

use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::time::Duration;

use chrono::DateTime;
use mas_core::{
    Commit, Constraint, Envelope, MetaKey, OutOpts, OutResult, Range, Space, SpaceError, Step,
    Stored, Template, Tuple,
};
use mas_trust::{DsseEnvelope, Observed, Predicate, TrustError, VerifiedStatement, Verifier};

use crate::FieldArg;

/// The space everything happens in unless told otherwise.
pub const DEFAULT_SPACE: &str = "dev";

/// Why a tuple is not what it should be, or an operation on typed tuples failed.
#[derive(Debug, thiserror::Error)]
pub enum VocabError {
    /// The tuple is of another kind.
    #[error("expected a {expected} tuple, found {found:?}")]
    WrongKind {
        /// The kind asked for.
        expected: &'static str,
        /// The tuple's kind.
        found: String,
    },
    /// A matchable field is missing.
    #[error("{kind}: field {field:?} is missing")]
    MissingField {
        /// The kind.
        kind: &'static str,
        /// The field.
        field: &'static str,
    },
    /// A matchable field has a value it cannot have.
    #[error("{kind}: field {field:?}: {why}")]
    BadField {
        /// The kind.
        kind: &'static str,
        /// The field.
        field: &'static str,
        /// What is wrong.
        why: String,
    },
    /// There is a matchable field the kind does not have.
    #[error("{kind}: unknown field {field:?}")]
    UnknownField {
        /// The kind.
        kind: &'static str,
        /// The field.
        field: String,
    },
    /// The payload is not what the kind prescribes.
    #[error("{kind}: payload: {why}")]
    BadPayload {
        /// The kind.
        kind: &'static str,
        /// What is wrong.
        why: String,
    },
    /// The signed statement is genuine but says something else than the tuple's fields.
    #[error("{kind}: field {field:?} disagrees with the signed statement")]
    Mismatch {
        /// The kind.
        kind: &'static str,
        /// The first field that disagrees.
        field: &'static str,
    },
    /// The signed statement was not accepted.
    #[error(transparent)]
    Trust(#[from] TrustError),
    /// The space refused or failed the operation.
    #[error(transparent)]
    Space(#[from] SpaceError),
}

impl VocabError {
    pub(crate) fn field(kind: &'static str, field: &'static str, why: impl Into<String>) -> Self {
        VocabError::BadField {
            kind,
            field,
            why: why.into(),
        }
    }
}

/// A tuple kind of sections 5 and 11.2, implemented by the structs in [`crate::kinds`].
pub trait Kind: Sized + Send + Sync {
    /// The tuple's `kind`.
    const KIND: &'static str;
    /// The names of all matchable fields. Every tuple of the kind has all of them.
    const FIELDS: &'static [&'static str];

    /// The dedup key the tables prescribe; `None` if the kind has none.
    fn dedup_key(&self) -> Option<String>;

    /// The tuple. Fails if a field holds something it must not, such as a name with a
    /// `/`, which would make keys ambiguous.
    fn to_tuple(&self, space: &str) -> Result<Tuple, VocabError>;

    /// Reads a tuple back. Strict: missing, unknown and malformed fields are errors, and
    /// so are unknown payload members.
    fn from_tuple(tuple: &Tuple) -> Result<Self, VocabError>;

    /// A template for this kind in [`DEFAULT_SPACE`].
    fn template() -> TemplateOf<Self> {
        Self::template_in(DEFAULT_SPACE)
    }

    /// A template for this kind in the given space.
    fn template_in(space: &str) -> TemplateOf<Self> {
        TemplateOf {
            template: Template::new(space, Self::KIND),
            kind: PhantomData,
        }
    }
}

/// A kind whose payload carries a signed statement a [`Verifier`] can judge. (The
/// trust policy is not one: only the root signs it, and [`Verifier::verify`] refuses it.)
pub trait SignedKind: Kind {
    /// The predicate type of the statement.
    type Statement: Predicate;

    /// The envelope, not yet verified.
    fn envelope(&self) -> &DsseEnvelope;

    /// Matchable fields and payload members that [`Typed::verify`] does not hold against
    /// the statement, or not in every case. Whoever may out the kind can put a genuine
    /// envelope under other values of these, so nothing that signatures are meant to
    /// protect may rest on them alone.
    const UNBOUND: &'static [&'static str];

    /// The first matchable field that contradicts the statement. Those in
    /// [`Self::UNBOUND`] may be wrong without being noticed.
    fn mismatch(
        &self,
        verified: &VerifiedStatement,
        statement: &Self::Statement,
    ) -> Option<&'static str>;
}

/// A [`Template`] for tuples of kind `T`. Each kind adds a method per field, which takes a
/// value, an array of alternatives or a [`Constraint`].
pub struct TemplateOf<T> {
    template: Template,
    kind: PhantomData<fn() -> T>,
}

impl<T> TemplateOf<T> {
    pub(crate) fn field<F>(mut self, name: &'static str, v: impl FieldArg<F>) -> Self {
        self.template = self.template.field(name, v.into_constraint());
        self
    }

    pub(crate) fn raw(mut self, name: &str, c: Constraint) -> Self {
        self.template = self.template.field(name, c);
        self
    }

    /// Selects from another space.
    pub fn in_space(mut self, space: &str) -> Self {
        self.template.space = space.to_owned();
        self
    }

    /// Constrains an envelope attribute.
    pub fn meta(mut self, key: MetaKey, c: impl Into<Constraint>) -> Self {
        self.template = self.template.meta(key, c);
        self
    }
}

impl<T> Clone for TemplateOf<T> {
    fn clone(&self) -> Self {
        TemplateOf {
            template: self.template.clone(),
            kind: PhantomData,
        }
    }
}

impl<T> fmt::Debug for TemplateOf<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.template.fmt(f)
    }
}

impl<T> Deref for TemplateOf<T> {
    type Target = Template;
    fn deref(&self) -> &Template {
        &self.template
    }
}

impl<T> From<TemplateOf<T>> for Template {
    fn from(t: TemplateOf<T>) -> Template {
        t.template
    }
}

/// An item read from the space, with what the hub stamped on it. Dereferences to the
/// item.
#[derive(Debug, Clone, PartialEq)]
pub struct Typed<T> {
    /// The item.
    pub item: T,
    /// The space it is in.
    pub space: String,
    /// The hub's envelope.
    pub envelope: Envelope,
}

impl<T> Deref for Typed<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.item
    }
}

impl<T: Kind> TryFrom<Stored> for Typed<T> {
    type Error = VocabError;
    fn try_from(stored: Stored) -> Result<Self, VocabError> {
        Ok(Typed {
            item: T::from_tuple(&stored.tuple)?,
            space: stored.tuple.space,
            envelope: stored.envelope,
        })
    }
}

impl<T: Kind> Typed<T> {
    /// The tuple's id.
    pub fn id(&self) -> u64 {
        self.envelope.id
    }

    /// When the hub saw the tuple: the revision and time stamped on it, never anything
    /// the author claims.
    pub fn observed(&self) -> Observed {
        Observed {
            rev: Some(self.envelope.rev),
            time: DateTime::from_timestamp_millis(self.envelope.created_at.0),
        }
    }

    /// Matches exactly this tuple. Tuples never change, so taking it is a compare-and-swap
    /// on the state that was read.
    pub fn this(&self) -> Template {
        Template::new(&self.space, T::KIND).id(self.id())
    }
}

impl<T: SignedKind> Typed<T> {
    /// The envelope together with the hub-observed values to verify it with.
    pub fn signed(&self) -> (&DsseEnvelope, Observed) {
        (self.item.envelope(), self.observed())
    }

    /// Verifies the envelope with the hub-observed values, and that the tuple's fields
    /// say what the statement says, except for those in [`SignedKind::UNBOUND`].
    pub fn verify(&self, verifier: &Verifier) -> Result<VerifiedStatement, VocabError> {
        let (envelope, observed) = self.signed();
        let verified = verifier.verify(envelope, observed)?;
        let field = match verified.get::<T::Statement>() {
            Some(statement) => self.item.mismatch(&verified, statement),
            None => {
                let found = verified.predicate().predicate_type();
                return Err(TrustError::PredicateType(found.into()).into());
            }
        };
        match field {
            Some(field) => Err(VocabError::Mismatch {
                kind: T::KIND,
                field,
            }),
            None => Ok(verified),
        }
    }
}

/// A tuple of the right kind that could not be read.
#[derive(Debug)]
pub struct Malformed {
    /// The tuple.
    pub stored: Stored,
    /// What is wrong with it.
    pub error: VocabError,
}

/// Result of [`scan_kind`].
#[derive(Debug)]
pub struct TypedSnapshot<T> {
    /// The revision the snapshot was taken at.
    pub rev: u64,
    /// Matches, in order of creation.
    pub items: Vec<Typed<T>>,
    /// Matches that are not valid tuples of the kind. They are kept apart so that one bad
    /// author cannot stop everybody's scans.
    pub malformed: Vec<Malformed>,
    /// Whether the limit cut the result short.
    pub truncated: bool,
}

/// Outs an item under its kind's dedup key. A dedup hit returns the existing tuple with
/// `created = false`, redacted if the caller may not read it.
pub async fn out_kind<T: Kind>(
    space: &(impl Space + ?Sized),
    space_name: &str,
    item: &T,
) -> Result<OutResult, VocabError> {
    out_kind_with(space, space_name, item, OutOpts::new()).await
}

/// [`out_kind`] with options, for example a TTL. The dedup key is always the kind's.
pub async fn out_kind_with<T: Kind>(
    space: &(impl Space + ?Sized),
    space_name: &str,
    item: &T,
    opts: OutOpts,
) -> Result<OutResult, VocabError> {
    let opts = OutOpts {
        dedup: item.dedup_key(),
        ..opts
    };
    Ok(space.out(item.to_tuple(space_name)?, opts).await?)
}

/// Waits for a match and reads it. Fails if the match is malformed; [`scan_kind`] gets
/// past such tuples.
pub async fn rd_kind<T: Kind>(
    space: &(impl Space + ?Sized),
    template: &TemplateOf<T>,
    timeout: Duration,
) -> Result<Option<Typed<T>>, VocabError> {
    let found = space.rd(template, timeout).await?;
    found.map(Typed::try_from).transpose()
}

/// All matches at one revision.
pub async fn scan_kind<T: Kind>(
    space: &(impl Space + ?Sized),
    template: &TemplateOf<T>,
    limit: usize,
) -> Result<TypedSnapshot<T>, VocabError> {
    let snapshot = space.scan(template, limit).await?;
    let mut out = TypedSnapshot {
        rev: snapshot.rev,
        items: Vec::new(),
        malformed: Vec::new(),
        truncated: snapshot.truncated,
    };
    for stored in snapshot.tuples {
        match T::from_tuple(&stored.tuple) {
            Ok(item) => out.items.push(Typed {
                item,
                space: stored.tuple.space,
                envelope: stored.envelope,
            }),
            Err(error) => out.malformed.push(Malformed { stored, error }),
        }
    }
    Ok(out)
}

/// All matches, however many there are, read `page` at a time.
///
/// For kinds that others can fill up with tuples that do not count: a scan that stops at a
/// limit never gets to the ones that do. A single page is a snapshot at one revision. With
/// more, `rev` is that of the first, whatever is added meanwhile is there or not, and a
/// tuple that is replaced meanwhile can be there together with its successor.
pub async fn scan_pages<T: Kind>(
    space: &(impl Space + ?Sized),
    template: &TemplateOf<T>,
    page: usize,
) -> Result<TypedSnapshot<T>, VocabError> {
    if template.meta.contains_key(&MetaKey::Id) {
        // Pages are told apart by id. A template about ids has to do with one page.
        return scan_kind(space, template, usize::MAX).await;
    }
    let page = page.max(1);
    let mut all = scan_kind(space, template, page).await?;
    while all.truncated {
        // Matches come in the order of their ids.
        let last = all.items.last().map(Typed::id);
        let last = last.max(all.malformed.last().map(|m| m.stored.id()));
        let Some(last) = last.and_then(|id| i64::try_from(id).ok()) else {
            break;
        };
        let newer = Range {
            min: Some(last.saturating_add(1)),
            max: None,
        };
        let rest = template.clone().meta(MetaKey::Id, Constraint::Range(newer));
        let next = scan_kind(space, &rest, page).await?;
        all.items.extend(next.items);
        all.malformed.extend(next.malformed);
        all.truncated = next.truncated;
    }
    Ok(all)
}

/// Replaces `old` by `new` in one step: takes exactly the tuple that was read and outs
/// its successor. `None` if `old` was not available within the timeout, because somebody
/// else changed it or holds a lease on it.
pub async fn transition<T: Kind>(
    space: &(impl Space + ?Sized),
    old: &Typed<T>,
    new: &T,
    timeout: Duration,
) -> Result<Option<Commit>, VocabError> {
    let step = Step::new().replace(old, new)?;
    Ok(space.step(&step, timeout).await?)
}

/// Typed operations inside a [`Step`].
pub trait StepExt: Sized {
    /// Appends an `out` of an item under its dedup key.
    fn out_kind<T: Kind>(self, space_name: &str, item: &T) -> Result<Self, VocabError>;

    /// Appends a `take` of exactly `old` and an `out` of `new` in the same space and trace.
    fn replace<T: Kind>(self, old: &Typed<T>, new: &T) -> Result<Self, VocabError>;
}

impl StepExt for Step {
    fn out_kind<T: Kind>(self, space_name: &str, item: &T) -> Result<Self, VocabError> {
        let opts = OutOpts {
            dedup: item.dedup_key(),
            ..OutOpts::new()
        };
        Ok(self.out_with(item.to_tuple(space_name)?, opts))
    }

    fn replace<T: Kind>(self, old: &Typed<T>, new: &T) -> Result<Self, VocabError> {
        let opts = OutOpts {
            dedup: new.dedup_key(),
            trace: old.envelope.trace.clone(),
            ..OutOpts::new()
        };
        Ok(self
            .take(old.this())
            .out_with(new.to_tuple(&old.space)?, opts))
    }
}
