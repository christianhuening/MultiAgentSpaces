use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mas_harness::Harness;
use mas_trust::{KeyPair, TaskRole, Verifier};
use mas_vocab::DEFAULT_SPACE;

/// Where programs look for the cluster to work on.
const KUBECONFIG: &str = "KUBECONFIG";

/// Who a worker works for, with what, and how patiently.
#[derive(Clone)]
pub struct WorkerConfig {
    /// The person whose agent this is: author of the patches, payer of the usage.
    pub person: String,
    /// Name of the kernel principal behind the space handle. Used in logs and idempotency
    /// keys; the kernel does its own authentication.
    pub principal: String,
    /// Signs patches. The trust policy must list it with role `agent` for `person`.
    pub key: KeyPair,
    /// Realms the person owns.
    pub realms: Vec<String>,
    /// Drives the agent.
    pub harness: Arc<dyn Harness>,
    /// Used instead of [`Self::harness`] for tasks of these roles. All must have the same
    /// mode and provider, because a worker has one capacity.
    pub harness_by_role: BTreeMap<TaskRole, Arc<dyn Harness>>,
    /// Where run directories are made. Should lie outside any git repository and hold
    /// nothing an agent must not read. A path of at most 28 characters leaves those of the
    /// directories that tests in Go make short enough for sockets, see [`mas_go::Go::environment`].
    pub workspace_root: PathBuf,
    /// The go command, which tasks in realms with tests in Go need unless their agent runs no
    /// programs. A bare name is looked up in `PATH`.
    pub go: PathBuf,
    /// Variables for the tests besides those that every run has, as a runner has them for its
    /// own (`test_env` in the table `[runner]` of its profile), such as `KUBEBUILDER_ASSETS`.
    /// The agent gets them as well, since it may start tests in its own way. `PATH`, `HOME` and
    /// names beginning with `MAS_` are refused.
    ///
    /// Many tests of controllers work on whatever cluster they find, and must not get at the
    /// person's by accident. So unless it is among these, `KUBECONFIG` is `/dev/null` for tests and
    /// agent, and neither has `KUBERNETES_SERVICE_HOST` and `KUBERNETES_SERVICE_PORT`, by which
    /// programs in a pod find the cluster that they run in.
    pub test_env: BTreeMap<String, String>,
    /// Name of the tuple space.
    pub space: String,
    /// Checks who wrote or signed realms, tasks and delegations before the worker relies on
    /// them. Newer trust policies are picked up from the space. Without one, all tuples are
    /// believed.
    pub verifier: Option<Verifier>,
    /// How long a task lease lasts without renewal. If the space cannot be reached for
    /// longer, the work goes on nevertheless: only the space can say that a lease is lost.
    pub lease_ttl: Duration,
    /// How often the lease is renewed; must be shorter than `lease_ttl`, and should be by a
    /// factor of three or so. Progress of the agent renews it up to twice as often.
    pub renew_interval: Duration,
    /// Longest time from claim to the end of the agent's run.
    pub max_wall_clock: Duration,
    /// Longest time for each step of the program with which tests in Go are run: downloading
    /// modules, a run of the tests, building without the provider's checkout. The default is that of a
    /// runner, whose limit for a run (`run_timeout` in the table `[runner]` of its profile) should
    /// not be longer than this one: an agent would see tests fail that pass there. Never more than
    /// what is left of [`Self::max_wall_clock`]. Tests in Python have no limit of their own.
    pub run_timeout: Duration,
    /// Most model turns, if the harness can enforce it.
    pub max_turns: Option<u32>,
    /// Most money per run, if the harness can enforce it.
    pub max_budget_usd: Option<f64>,
    /// Longest time for computing, storing and offering the patch, and for each of the
    /// other writes that end a run. Within it, they are repeated if the space or the blob
    /// store cannot be reached. An offer that is still unconfirmed is tried once more.
    pub finish_timeout: Duration,
    /// Life of the `capacity` tuple; refreshed three times as often. The space never forgets
    /// a refresh, so an idle worker should not make too many.
    pub capacity_ttl: Duration,
    /// For how long at most a patch for a contract that is not decided keeps this worker from
    /// starting another task for one in the same realm, unless the merge actor holds it. Work for
    /// tickets neither waits for that nor keeps anything waiting.
    pub patch_wait: Duration,
    /// How long to pause after a refusal, or a limit without a known end.
    pub limit_default: Duration,
    /// Longest pause after a limit, whatever the provider says.
    pub limit_max: Duration,
    /// Longest time between two looks for work while idle; new tasks are noticed at once.
    pub poll_interval: Duration,
    /// Refusals by the model after which this worker leaves a task alone. Runs of the agent
    /// that fail are counted by the space instead, for all workers together, and so are refusals of
    /// work for a ticket.
    pub max_refusals: u32,
    /// Pause before trying a task again that was released because the model declined it or
    /// because something failed before the agent's model did anything; doubles with each
    /// further time, up to an hour or five minutes respectively. After a failed run it is the
    /// space that makes everybody wait.
    pub failure_backoff: Duration,
    /// Values that must not appear in a patch, in addition to those of environment
    /// variables with credential-like names: for example a space token read from a file.
    /// As with those, values shorter than eight bytes are ignored. [`Self::key`] is looked
    /// for in any case and need not be listed.
    pub secrets: Vec<String>,
}

impl WorkerConfig {
    /// A configuration with defaults for everything that is optional.
    pub fn new(
        person: impl Into<String>,
        principal: impl Into<String>,
        key: KeyPair,
        realms: impl IntoIterator<Item = impl Into<String>>,
        workspace_root: impl Into<PathBuf>,
        harness: Arc<dyn Harness>,
    ) -> Self {
        WorkerConfig {
            person: person.into(),
            principal: principal.into(),
            key,
            realms: realms.into_iter().map(Into::into).collect(),
            harness,
            harness_by_role: BTreeMap::new(),
            workspace_root: workspace_root.into(),
            go: "go".into(),
            test_env: BTreeMap::new(),
            space: DEFAULT_SPACE.into(),
            verifier: None,
            lease_ttl: Duration::from_secs(120),
            renew_interval: Duration::from_secs(30),
            max_wall_clock: Duration::from_secs(60 * 60),
            run_timeout: Duration::from_secs(300),
            max_turns: None,
            max_budget_usd: None,
            finish_timeout: Duration::from_secs(120),
            capacity_ttl: Duration::from_secs(15 * 60),
            patch_wait: Duration::from_secs(5 * 60),
            limit_default: Duration::from_secs(15 * 60),
            limit_max: Duration::from_secs(8 * 24 * 60 * 60),
            poll_interval: Duration::from_secs(5),
            max_refusals: 5,
            failure_backoff: Duration::from_secs(5),
            secrets: Vec::new(),
        }
    }

    /// The harness for tasks of a role.
    pub(crate) fn harness_for(&self, role: TaskRole) -> &Arc<dyn Harness> {
        self.harness_by_role.get(&role).unwrap_or(&self.harness)
    }

    /// What an agent has in its environment besides what its harness gives it: also one in
    /// whose place the worker runs the tests.
    pub(crate) fn agent_env(&self) -> BTreeMap<String, String> {
        let mut env = self.test_env.clone();
        env.entry(KUBECONFIG.into())
            .or_insert_with(|| "/dev/null".into());
        env
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        for (name, value) in [
            ("renew_interval", self.renew_interval),
            ("max_wall_clock", self.max_wall_clock),
            ("run_timeout", self.run_timeout),
            ("finish_timeout", self.finish_timeout),
            ("capacity_ttl", self.capacity_ttl),
            ("limit_default", self.limit_default),
            ("limit_max", self.limit_max),
            ("poll_interval", self.poll_interval),
        ] {
            if value < Duration::from_millis(1) {
                return Err(format!("{name} is shorter than a millisecond"));
            }
        }
        if self.renew_interval >= self.lease_ttl {
            return Err("renew_interval must be shorter than lease_ttl".into());
        }
        let caps = self.harness.caps();
        for (role, harness) in &self.harness_by_role {
            let other = harness.caps();
            if (other.mode, &other.provider) != (caps.mode, &caps.provider) {
                return Err(format!(
                    "the harness for {role:?} tasks has another mode or provider"
                ));
            }
        }
        for (name, value) in &self.test_env {
            if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
                return Err(format!("test_env: {name:?} cannot be a variable"));
            }
            // Runs have their own, and an agent finds its programs and its login by them.
            if matches!(name.as_str(), "PATH" | "HOME") || name.starts_with("MAS_") {
                return Err(format!("test_env must not have {name}"));
            }
        }
        if self.max_refusals == 0 {
            return Err("max_refusals is zero".into());
        }
        Ok(())
    }
}
