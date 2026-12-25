//! What is written into the space, and by whom.

use std::time::Duration;

use chrono::DateTime;
use mas_core::{Commit, OutResult, Space, SpaceError, Step};
use mas_trust::{sign_statement, Audience, Statement, TaskRole};
use mas_vocab::kinds::{
    Change, ContextDoc, Delegation, Dependency, IssueState, Lineage, OpenTo, Question, Task,
    TaskBrief,
};
use mas_vocab::{out_kind, rd_kind, transition, Kind, StepExt, DEFAULT_SPACE, FIRST_ROUND};

use crate::{names, policies, DemoError, DemoWorld, Language, CONSUMERS, CONTRACT, PERSONS};

/// 2100-01-01T00:00:00Z: fixed, so that delegations are reproducible.
const DELEGATIONS_EXPIRE: i64 = 4_102_444_800;

const NOW: Duration = Duration::ZERO;

impl DemoWorld {
    /// Puts the starting state into the space: trust policy, realms, policies, kits, the
    /// contract's lineage at d0 and the dependencies.
    ///
    /// `handle` gives access as the named principal: `admin` for the trust policy and each
    /// realm's owner for the rest. With a kernel, pass `|p| kernel.handle(p)`. What is there
    /// already (by dedup key) is left as it is, so seeding twice is harmless.
    pub async fn seed<S: Space>(
        &self,
        handle: impl Fn(&str) -> Result<S, SpaceError>,
    ) -> Result<(), DemoError> {
        let admin = handle(names::ADMIN)?;
        out_kind(&admin, DEFAULT_SPACE, self.trust_policy()).await?;

        for realm in self.realms() {
            let owner = handle(&names::owner(&realm.tuple.owner))?;
            out_kind(&owner, DEFAULT_SPACE, &realm.tuple).await?;
            out_kind(&owner, DEFAULT_SPACE, &realm.signed_policy).await?;
        }

        let provider = handle(&names::owner(&self.provider().tuple.owner))?;
        for kit in self.kits().all() {
            out_kind(&provider, DEFAULT_SPACE, kit).await?;
        }
        out_kind(&provider, DEFAULT_SPACE, &lineage(self.d0())).await?;

        for name in CONSUMERS {
            if self.options.omit_dependencies.iter().any(|r| r == name) {
                continue;
            }
            let owner = handle(&names::owner(&self.realm(name)?.tuple.owner))?;
            let dependency = Dependency {
                realm: name.into(),
                contract: CONTRACT.into(),
            };
            out_kind(&owner, DEFAULT_SPACE, &dependency).await?;
        }
        Ok(())
    }

    /// The breaking change d0 -> d1, with the kits the provider's own patches must pass.
    pub fn change(&self) -> Change {
        let description = match self.language() {
            Language::Python => {
                "The item field \"qty\" is renamed to \"quantity\"; type and meaning \
                 stay the same. For a while the provider serves both fields and \
                 leaves \"qty\" out when the environment variable MAS_OLD_PATH is \
                 \"off\"; then \"qty\" is removed."
            }
            Language::Go => {
                "In the custom resource Item, the field \"qty\" of the spec is renamed to \
                 \"quantity\"; type and meaning stay the same. In Go, ItemSpec.Qty becomes \
                 ItemSpec.Quantity. For a while the provider serves both fields and leaves \
                 \"qty\" out when it is compiled with the build tag mas_old_path_off; then \
                 \"qty\" is removed."
            }
        };
        Change {
            contract: CONTRACT.into(),
            from: self.d0().into(),
            to: self.d1().into(),
            realm: self.provider().tuple.realm.clone(),
            breaking: true,
            require: policies::change_require(self.kits()),
            description: description.into(),
            context: vec![self.new_contract_doc()],
        }
    }

    /// The provider's first task, which goes with [`Self::change`].
    pub fn expand_task(&self) -> Task {
        let provider = self.provider();
        let contract_file = self.language().contract_file();
        let (objective, constraints, result) = match self.language() {
            Language::Python => (
                "Serve every inventory item with the new field \"quantity\" in \
                 addition to the old field \"qty\", both with the same value. \
                 When the environment variable MAS_OLD_PATH is \"off\" at the time \
                 of a call, leave \"qty\" out; otherwise serve both.",
                [
                    "Do not touch anything below tests/.",
                    "Python standard library only.",
                ],
                "inventory_api serves both fields",
            ),
            Language::Go => (
                "Give the spec of the custom resource Item the new field \"quantity\", in Go \
                 ItemSpec.Quantity, in addition to the old field \"qty\", ItemSpec.Qty, both \
                 with the same value in every item. When compiled with the build tag \
                 mas_old_path_off, ItemSpec must not have the old field; otherwise it has both. \
                 So put the type and whatever sets the old field into two files: one with \
                 \"//go:build !mas_old_path_off\" for both fields, and one with \
                 \"//go:build mas_old_path_off\" for the new one alone.",
                [
                    "Do not add, change or delete any *_test.go file, nor anything in a testdata \
                     directory.",
                    "Go standard library only.",
                ],
                "The module compiles with the build tag and without, and has the fields as \
                 described",
            ),
        };
        Task {
            realm: provider.tuple.realm.clone(),
            contract: CONTRACT.into(),
            target: self.d1().into(),
            role: TaskRole::Expand,
            round: FIRST_ROUND,
            open_to: OpenTo::Owner,
            obligation: None,
            brief: TaskBrief {
                objective: objective.into(),
                context: vec![self.new_contract_doc()],
                constraints: constraints.map(String::from).to_vec(),
                expected_output: format!(
                    "{result}, and {contract_file} has exactly the content given in the context."
                ),
            },
            base_hint: Some(provider.head.clone()),
            fixture: None,
        }
    }

    fn new_contract_doc(&self) -> ContextDoc {
        ContextDoc {
            name: self.language().contract_file().into(),
            content: self.new_contract.clone(),
        }
    }

    /// Section 6 step 1, to be made as `owner-alice`: moves the lineage from d0 to d1 and
    /// outs the change and the expand task, all or nothing. `None` if the lineage is not at
    /// d0 (any more): somebody else's proposal won.
    pub async fn propose_change(
        &self,
        space: &(impl Space + ?Sized),
    ) -> Result<Option<Commit>, DemoError> {
        let at_d0 = Lineage::template().contract(CONTRACT).head(self.d0());
        let step = Step::new()
            .take(at_d0.into())
            .out_kind(DEFAULT_SPACE, &lineage(self.d1()))?
            .out_kind(DEFAULT_SPACE, &self.change())?
            .out_kind(DEFAULT_SPACE, &self.expand_task())?;
        Ok(space.step(&step, NOW).await?)
    }

    /// A delegation signed by the owner of `realm`: `grantee` may offer patches for the
    /// contract to the realm's source directories, not to its tests, until the year 2100.
    pub fn delegation(&self, realm: &str, grantee: &str) -> Result<Delegation, DemoError> {
        if !PERSONS.contains(&grantee) {
            return Err(DemoError::unknown("person", grantee));
        }
        let realm = self.realm(realm)?;
        let statement = mas_trust::Delegation {
            audience: Audience::new(self.space_id()),
            realm: realm.tuple.realm.clone(),
            grantee: grantee.into(),
            contract: CONTRACT.into(),
            paths: realm.source_paths.clone(),
            expires_at: DateTime::from_timestamp(DELEGATIONS_EXPIRE, 0).unwrap_or_default(),
        };
        let key = self.key(&names::owner(&realm.tuple.owner))?;
        Ok(Delegation {
            realm: statement.realm.clone(),
            grantee: statement.grantee.clone(),
            contract: statement.contract.clone(),
            envelope: sign_statement(&Statement::new(statement)?, key)?,
        })
    }

    /// Outs [`Self::delegation`], to be made as the owner of `realm`. In the scenario dave is
    /// away and has delegated: `delegate(&owner_dave, "d", "alice")`.
    pub async fn delegate(
        &self,
        space: &(impl Space + ?Sized),
        realm: &str,
        grantee: &str,
    ) -> Result<OutResult, DemoError> {
        let delegation = self.delegation(realm, grantee)?;
        Ok(out_kind(space, DEFAULT_SPACE, &delegation).await?)
    }

    /// Raises an open question about the contract, which blocks the removal. Anybody may.
    /// `locus` says what it is about and identifies it: a locus that already has a question,
    /// open or closed, gets no second one (`created` is false).
    pub async fn ask_question(
        &self,
        space: &(impl Space + ?Sized),
        locus: &str,
        text: &str,
    ) -> Result<OutResult, DemoError> {
        let question = Question {
            contract: CONTRACT.into(),
            locus: locus.into(),
            state: IssueState::Open,
            text: text.into(),
            answer: None,
        };
        Ok(out_kind(space, DEFAULT_SPACE, &question).await?)
    }

    /// Answers and closes the open question at `locus`, to be made as an owner. `None` if
    /// there is none.
    pub async fn close_question(
        &self,
        space: &(impl Space + ?Sized),
        locus: &str,
        answer: &str,
    ) -> Result<Option<Commit>, DemoError> {
        let open = Question::template()
            .contract(CONTRACT)
            .locus(locus)
            .state(IssueState::Open);
        let Some(question) = rd_kind(space, &open, NOW).await? else {
            return Ok(None);
        };
        let closed = Question {
            state: IssueState::Closed,
            answer: Some(answer.into()),
            ..question.item.clone()
        };
        Ok(transition(space, &question, &closed, NOW).await?)
    }
}

fn lineage(head: &str) -> Lineage {
    Lineage {
        contract: CONTRACT.into(),
        head: head.into(),
    }
}
