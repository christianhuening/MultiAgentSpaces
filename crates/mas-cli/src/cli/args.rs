//! The command line.

// The comments are printed as help texts, where Markdown would show.
#![allow(rustdoc::invalid_html_tags)]

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::Span;

const TUPLES: &str = "\
FIELDS are written name=value. true, false and integers are what they look like, text in \
double quotes is a JSON string (\"12\"), everything else is a string as it stands. In a \
template a value may also be a constraint in JSON: '{\"in\":[\"b\",\"c\"]}', '{\"ne\":\"x\"}', \
'{\"prefix\":\"x\"}', '{\"range\":{\"min\":2}}', '{\"exists\":true}', '{\"missing\":true}'. Names \
with @ in front are attributes of the envelope: @id, @author, @owner, @role, @provider, \
@model, @attempt, @leased, @dead.";

const MANIFEST: &str = r#"Most work comes as tickets: issues on GitHub with a label, if there is a table [github], or "mas
ticket new". Agents write tests that fail and then the code that makes them pass, in as many of the
repositories as it takes. Contracts are an extra, for what one repository provides and others depend
on: with them, everybody adapts to a breaking change before the old behaviour goes.

A repository in Go is one module, whose go.mod is in test_dir. Its files that build constraints leave
out are neither compiled nor tested, unless build_tags has their tag. A manifest, usually called
space.toml:

  space_id = "acme-dev"            # named by all evidence; cannot change
  trust_domain = "acme"            # likewise
  [hub]
  url = "https://hub.acme.example" # how everybody reaches the hub
  listen = "127.0.0.1:7300"        # what the hub listens on
  [github]                         # leave it out to do without GitHub
  label = "mas"                    # default; has an issue worked on
  answer_label = "mas-question"    # default; has a question in an issue answered
  # api = "https://github.acme.example/api/v3"        # if it is not github.com
  # account = "my-app[bot]"        # only for the token of a GitHub App
  [[people]]
  name = "ann"
  [[people]]
  name = "ben"                     # made his keys himself, with "mas key new"
  owner_key = { public = "<64 hex digits>", file = "/home/ben/.mas/owner.json" }
  agent_key = { public = "<64 hex digits>", file = "/home/ben/.mas/agent.json" }
  [[realms]]
  name = "catalog"
  owner = "ann"
  repo = "https://github.com/acme/catalog"            # takes the tickets of acme/catalog
  branch = "main"                  # default
  framework = "python-unittest"    # default; or "go-test"
  test_dir = "tests"               # default; for go-test the directory of go.mod, by default "."
  [realms.policy]                  # all optional
  patch_from = ["ben"]             # whose agents may work here, besides the owner's
  min_green_runs = 2               # runs in which the new tests must pass with the code
  max_skipped = 0
  forbid_paths = ["ci/**"]         # besides the tests, which only a task to write tests may touch
  [[realms]]
  name = "shop"
  owner = "ben"
  repo = "ssh://git@git.acme.example/shop.git"
  github = "acme/shop"             # if repo does not say; "" for none
  framework = "go-test"
  # Only for go-test: tags for all builds, and packages whose tests are compiled but not run.
  go = { build_tags = ["netgo"], skip_packages = ["./test/e2e/..."] }
  [realms.policy]
  kits_by_others = true            # who signed for the tests did not write the patch
  # From here on it is about contracts. provides and consumes can stand with the rest of a realm.
  [[realms]]
  name = "pricing"
  owner = "ann"
  repo = "https://github.com/acme/pricing"
  provides = ["price"]
  source_paths = ["pricing/**"]    # what "mas delegate --manifest" opens
  [[realms]]
  name = "invoice"
  owner = "ben"
  repo = "https://github.com/acme/invoice"
  source_paths = ["pkg/**", "go.mod", "go.sum"]       # and "vendor/**", if there is one
  framework = "go-test"
  consumes = ["price"]
  [contracts.price]
  file = "contract/price.json"     # its SHA-256 names the version; or: version = "v1"
"#;

const WORKER: &str = "\
The worker takes tasks for all realms in the profile, which are those whose policy accepts patches \
from its person. For tickets they are: test, to write tests that fail; code, to make them pass; \
answer, to find something out. For a change of a contract: expand, to add the new behaviour beside \
the old; adapt, to move a consumer to it; contract, to remove the old. An agent for a ticket reads how \
to report what it found, and which other work it needs, in its task.

What follows -- depends on the harness. command: the program with its arguments, for all tasks \
without a program of their own. The last line that it prints counts as its message; an agent \
for a ticket that has more to say writes MAS_REPORT.json. claude: arguments for the CLI, instead of \
--add-dir .. --permission-mode acceptEdits --allowedTools \
'Bash(python3:*),Bash(../check/run:*),Bash(go:*),Bash(gofmt:*)', which lets it run the tests. That \
is no confinement: python3 and go can start any program, with all your rights.

Limits for each task go into the table [worker] of the profile: max_wall_clock (60m unless set), \
max_turns (unless set, 100 with api and no limit with claude) and max_budget_usd (claude only; no \
limit unless set).

For repositories in Go, the same table has go, the place of Go if it is not in PATH; run_timeout, \
after which a run of the tests with ../check/run is cut off (5m unless set, like that of the runner); \
and test_env, the variables that tests need. ../check/run gives them no others: \
test_env = { KUBEBUILDER_ASSETS = \"/path/to/assets\" }, for example.";

const KIT: &str = "\
Python: DIR has the test*.py files themselves. Its content takes the place of test_dir in the \
provider's repository.

Go: DIR has *_test.go files and testdata directories only, at the places they have in the module: \
what is to be prices/price_test.go there is DIR/prices/price_test.go. They take the place of all \
test files of the provider, while its testdata directories stay, with those of the kit over them. \
Files that no build includes are refused, and files in another module than that of test_dir.

A new-shape kit that uses what the change is to add does not compile yet, which counts as failing. \
It is refused if no change of the provider could mend it, such as a syntax error or a module that \
go.mod does not require. A removal kit should compile while only the old behaviour is there, or its \
failing says nothing: look for a field with package reflect, for example.

See from what is printed that the tests fail for the reason you mean. A change pins its kits: a \
wrong one cannot be exchanged, and blocks the contract.

The tests are run as the runner runs them: they get no variables of your shell, and files of the kit \
are not executable. The settings python, go, go_env, test_env, test_path, run_timeout and \
prepare_timeout in the table [runner] of your profile hold for this, too.";

const DELEGATE: &str = "\
The adaptation of a consumer in Go changes go.mod and go.sum as well, and vendor/ if there is one. \
Allow them, too: --path 'pkg/**' --path go.mod --path go.sum --path 'vendor/**'.";

const DOCTOR: &str = "\
For the bridge, it asks GitHub about the token, the repositories and the labels, with the token from \
the environment as \"mas run bridge\" has it. It changes nothing there.

The runner's tests are run as it will run them later: with test_path as their PATH, test_env as their \
other variables, and cut off after run_timeout, all in the table [runner] of the profile.";

const EXIT: &str = "\
Exit status: 0 on success, 1 on failure, 2 for a wrong command line, 3 if nothing matched in \
time.";

/// Coordinates engineering work across people and repositories through a shared tuple space.
#[derive(Debug, Parser)]
#[command(name = "mas", version, after_help = EXIT)]
pub struct Cli {
    /// Options for all commands.
    #[command(flatten)]
    pub global: Global,
    /// What to do.
    #[command(subcommand)]
    pub command: Command,
}

#[allow(missing_docs)]
#[derive(Debug, Clone, Args)]
pub struct Global {
    /// Your profile: who you are and how to reach the hub.
    #[arg(long, global = true, env = "MAS_PROFILE", value_name = "FILE")]
    pub profile: Option<PathBuf>,
    /// Print JSON instead of text, where a command has something to report.
    #[arg(long, global = true)]
    pub json: bool,
    /// Log details, and show digests and commits in full.
    #[arg(long, global = true)]
    pub verbose: bool,
}

/// All commands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the hub until SIGINT, SIGTERM or SIGHUP. A second SIGINT or SIGTERM ends it at once.
    Serve(Serve),
    /// Demo worlds: repositories, keys, a server configuration and a profile per principal.
    #[command(subcommand)]
    World(World),
    /// Play a whole story with real processes and scripted agents: a ticket from its label to the
    /// closed issue, or a breaking change of a contract. Needs no profile.
    Demo(Demo),

    /// Run an actor until SIGINT, SIGTERM or SIGHUP. A second SIGINT or SIGTERM ends it at once,
    /// without giving back what it has claimed.
    #[command(subcommand)]
    Run(Run),

    /// Make a key of your own, or show its public half for the manifest.
    #[command(subcommand)]
    Key(Key),
    /// Make the keys, tokens, trust policy, hub configuration and profiles for a group with
    /// repositories of its own.
    #[command(after_help = MANIFEST)]
    Init(Init),
    /// Bring what "mas init" made up to date with a manifest that has changed, or revoke a
    /// key. Signs a new trust policy with the root key.
    Reissue(Reissue),
    /// Put into the space what the manifest says: trust policy, realms with their policies,
    /// dependencies and first contract versions. Harmless to repeat.
    Apply(Apply),
    /// Check your setup before an agent spends anything: hub, token, key, repositories,
    /// programs.
    ///
    /// For the runner, this also runs the tests of all repositories once. If they are in Go,
    /// building everything for the first time can take minutes.
    #[command(after_help = DOCTOR)]
    Doctor(Doctor),

    /// Work for agents: start it, see where it stands, withdraw it. Issues on GitHub become
    /// tickets by themselves, see "mas run bridge".
    #[command(subcommand)]
    Ticket(Ticket),
    /// Problems that wait for a person.
    #[command(subcommand)]
    Problem(Problem),
    /// Where all the work stands and what it waits for: tickets first, then changes of contracts.
    Status {
        /// Only this ticket, or only the change of this contract.
        name: Option<String>,
    },
    /// Who worked for whom and on whose account, as the workers report it.
    Ledger {
        /// Only the work for this ticket, by its id or as on GitHub, such as acme/shop#12, or for
        /// this contract.
        name: Option<String>,
    },

    /// Test kits that go with a change of your contract.
    #[command(subcommand)]
    Kit(Kit),
    /// Propose a change to a contract, together with the provider's first task: either from
    /// a FILE, or from a new version of the contract with --contract and --new.
    Propose(Box<Propose>),
    /// Sign and publish a permission for somebody to offer patches to your realm.
    #[command(after_help = DELEGATE)]
    Delegate(Delegate),
    /// Take such a permission back.
    Undelegate {
        /// Your realm.
        realm: String,
        /// The person.
        grantee: String,
        /// The contract it was for.
        #[arg(long)]
        contract: String,
    },
    /// Raise a question about a contract. It holds back the removal of old behaviour.
    Ask {
        /// The contract.
        contract: String,
        /// What part of it, in any notation.
        locus: String,
        /// The question.
        text: String,
    },
    /// Answer and close a question.
    Close {
        /// The contract.
        contract: String,
        /// The locus of the question.
        locus: String,
        /// The answer.
        answer: String,
    },

    /// Signed evidence for people without access to the hub.
    #[command(subcommand)]
    Evidence(Evidence),
    /// Check that replaying the log gives the state in a hub's database. The hub must be
    /// stopped.
    Replay {
        /// The hub's database.
        #[arg(long, value_name = "FILE")]
        database: PathBuf,
    },

    /// Put a tuple into the space.
    #[command(after_help = TUPLES)]
    Out(Out),
    /// Read one matching tuple.
    #[command(after_help = TUPLES)]
    Rd {
        /// What to look for.
        #[command(flatten)]
        template: Pattern,
        /// How long to wait for a match.
        #[arg(long, default_value = "0s", value_name = "DURATION")]
        wait: Span,
    },
    /// List all matching tuples.
    #[command(after_help = TUPLES)]
    Scan {
        /// What to look for.
        #[command(flatten)]
        template: Pattern,
        /// At most this many.
        #[arg(long, default_value_t = 1_000)]
        limit: usize,
    },
    /// Claim one matching tuple for a while. Prints the fence for the operations below.
    #[command(after_help = TUPLES)]
    Claim {
        /// What to look for.
        #[command(flatten)]
        template: Pattern,
        /// How long the claim holds unless renewed.
        #[arg(long, default_value = "60s", value_name = "DURATION")]
        lease: Span,
        /// How long to wait for a match.
        #[arg(long, default_value = "0s", value_name = "DURATION")]
        wait: Span,
    },
    /// Extend a claim.
    Renew {
        /// The tuple and your claim on it.
        #[command(flatten)]
        claim: Claim,
        /// How long it holds from now on.
        #[arg(long, default_value = "60s", value_name = "DURATION")]
        lease: Span,
    },
    /// Give a claimed tuple back, unharmed.
    Release {
        /// The tuple and your claim on it.
        #[command(flatten)]
        claim: Claim,
        /// Why.
        #[arg(long, default_value = "by hand")]
        reason: String,
    },
    /// Give a claimed tuple back and count the attempt as failed.
    Fail {
        /// The tuple and your claim on it.
        #[command(flatten)]
        claim: Claim,
        /// Why.
        #[arg(long, default_value = "by hand")]
        reason: String,
    },
    /// Carry out a transaction: guards and outs, all or nothing.
    Step {
        /// JSON file {"guards": [...], "ops": [...]}; - for standard input.
        #[arg(default_value = "-")]
        file: String,
        /// How long to wait until the guards hold.
        #[arg(long, default_value = "0s", value_name = "DURATION")]
        wait: Span,
    },
    /// Follow what happens in the space.
    #[command(after_help = TUPLES)]
    Watch {
        /// Kind of tuple; all but capacity if omitted.
        kind: Option<String>,
        /// Conditions on that kind.
        #[arg(value_name = "FIELDS")]
        fields: Vec<String>,
        /// Begin after this revision instead of now. 0 is the beginning of the space.
        #[arg(long, value_name = "REVISION")]
        from: Option<u64>,
    },
    /// Who the hub takes you for, and where the space stands.
    Info,
    /// The hub's log. For principals with the role admin.
    Log {
        /// Begin after this revision.
        #[arg(long, default_value_t = 0, value_name = "REVISION")]
        from: u64,
        /// At most this many entries.
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// The hub's store for diffs, kits and logs.
    #[command(subcommand)]
    Blob(Blob),
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
pub struct Serve {
    /// Server configuration, TOML or JSON.
    #[arg(long, value_name = "FILE")]
    pub config: PathBuf,
    /// Print "ready URL" on standard output once requests are answered.
    #[arg(long)]
    pub print_ready: bool,
    /// Also stop at the end of standard input.
    #[arg(long, hide = true)]
    pub until_stdin_closes: bool,
}

#[allow(missing_docs)]
#[derive(Debug, Subcommand)]
pub enum World {
    /// Create a world in a new directory. It cannot be moved afterwards.
    Create {
        /// The directory; must be missing or empty.
        dir: PathBuf,
        /// Address of the hub.
        #[arg(long, default_value_t = SocketAddr::from((Ipv4Addr::LOCALHOST, 7_300)))]
        listen: SocketAddr,
        /// What the services are written in.
        #[arg(long, value_enum, default_value_t = DemoLanguage::Python)]
        language: DemoLanguage,
        /// Directory with the demo's services, kits and scripted agents in that language.
        #[arg(long, value_name = "DIR")]
        fixtures: Option<PathBuf>,
        /// Seconds instead of minutes for leases and deadlines.
        #[arg(long)]
        fast: bool,
    },
    /// Put the starting state into the space. The hub must be running.
    Seed {
        /// The world's directory.
        dir: PathBuf,
    },
}

/// What the demo's services are written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DemoLanguage {
    /// Python packages. Needs python3.
    Python,
    /// Go modules. For the story contract, a Kubernetes operator with a custom resource and
    /// controllers that read it, reduced to what the change touches. Needs Go, and no cluster.
    Go,
}

impl From<DemoLanguage> for mas_demo::Language {
    fn from(language: DemoLanguage) -> Self {
        match language {
            DemoLanguage::Python => mas_demo::Language::Python,
            DemoLanguage::Go => mas_demo::Language::Go,
        }
    }
}

/// Which agent the demo's honest workers drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DemoHarness {
    /// Shell scripts that make the right changes. No model, no cost.
    Scripted,
    /// Your own Claude CLI, on your subscription.
    Claude,
}

/// What the demo plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DemoStory {
    /// An issue on a simulated GitHub needs changes in two repositories. Three people's agents
    /// share the work, and one worker is killed on the way.
    Tickets,
    /// A breaking change of a contract travels from its provider to three consumers.
    Contract,
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
pub struct Demo {
    /// Which story to play.
    #[arg(value_enum, value_name = "STORY", default_value_t = DemoStory::Tickets)]
    pub story: DemoStory,
    /// Where to put repositories, keys, database and logs. Must be missing or empty. A
    /// temporary directory if omitted.
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// Keep the temporary directory.
    #[arg(long)]
    pub keep: bool,
    /// What the repositories are written in. The story is the same.
    #[arg(long, value_enum, default_value_t = DemoLanguage::Python)]
    pub language: DemoLanguage,
    /// Who does the work of the honest agents.
    #[arg(long, value_enum, default_value_t = DemoHarness::Scripted)]
    pub harness: DemoHarness,
    /// With --harness claude: the program to start. Found in PATH as claude if omitted.
    #[arg(long, value_name = "PROGRAM")]
    pub claude_bin: Option<PathBuf>,
    /// With --harness claude: the model to ask for.
    #[arg(long)]
    pub model: Option<String>,
    /// Port of the hub on this machine. A free one if omitted.
    #[arg(long)]
    pub port: Option<u16>,
    /// Directory with the story's repositories and scripted agents in that language.
    #[arg(long, value_name = "DIR")]
    pub fixtures: Option<PathBuf>,
}

#[allow(missing_docs)]
#[derive(Debug, Subcommand)]
pub enum Run {
    /// Execute test requests and sign the results. Runs code from the repositories: use an
    /// isolated machine or container for code you do not trust.
    Runner(#[command(flatten)] Length),
    /// Apply the flow rules: the jobs of tickets and their tasks, and what follows from changes of
    /// contracts.
    Flow(#[command(flatten)] Length),
    /// Judge patches for the realms of the profile and merge those that are proven.
    Merge(#[command(flatten)] Length),
    /// Work on tasks with an agent, on the account of the profile's person.
    Worker(Box<Worker>),
    /// Make tickets of the issues on GitHub that have the label, and write there what becomes of
    /// them. The token comes from the environment variable that the profile names,
    /// MAS_GITHUB_TOKEN unless the manifest says otherwise.
    Bridge(#[command(flatten)] Length),
}

#[allow(missing_docs)]
#[derive(Debug, Clone, Args)]
pub struct Length {
    /// Do one piece of work, then end. For flow: one pass over the rules. For bridge: one over the
    /// issues.
    #[arg(long)]
    pub once: bool,
    /// With --once: give up if nothing turns up for this long, or the hub does not, with exit
    /// status 3. Work that has turned up is finished, however long that takes. Waits forever
    /// if omitted.
    #[arg(long, value_name = "DURATION", requires = "once")]
    pub wait: Option<Span>,
    /// Also stop at the end of standard input.
    #[arg(long, hide = true)]
    pub until_stdin_closes: bool,
}

/// Kinds of agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HarnessKind {
    /// A program of your own that is no model: a script that edits the checkout it is
    /// started in.
    Command,
    /// Your own Claude CLI, logged in with your subscription.
    Claude,
    /// The Messages API with your own key.
    Api,
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
#[command(after_help = WORKER)]
pub struct Worker {
    #[command(flatten)]
    pub length: Length,
    /// What kind of agent to drive.
    #[arg(long, value_enum)]
    pub harness: HarnessKind,
    /// command: program for tasks of the role test.
    #[arg(long, value_name = "PROGRAM")]
    pub test: Option<PathBuf>,
    /// command: program for tasks of the role code.
    #[arg(long, value_name = "PROGRAM")]
    pub code: Option<PathBuf>,
    /// command: program for tasks of the role answer.
    #[arg(long, value_name = "PROGRAM")]
    pub answer: Option<PathBuf>,
    /// command: program for tasks of the role expand.
    #[arg(long, value_name = "PROGRAM")]
    pub expand: Option<PathBuf>,
    /// command: program for tasks of the role adapt.
    #[arg(long, value_name = "PROGRAM")]
    pub adapt: Option<PathBuf>,
    /// command: program for tasks of the role contract.
    #[arg(long, value_name = "PROGRAM")]
    pub contract: Option<PathBuf>,
    /// claude: the program to start.
    #[arg(long, value_name = "PROGRAM", default_value = "claude")]
    pub claude_bin: PathBuf,
    /// claude, api: the model to ask for. Required for api.
    #[arg(long)]
    pub model: Option<String>,
    /// api: base URL of the API.
    #[arg(long, value_name = "URL", default_value = crate::actors::DEFAULT_API_URL)]
    pub api_url: String,
    /// api: NAME of the environment variable that holds the key.
    #[arg(long, value_name = "NAME", default_value = "ANTHROPIC_API_KEY")]
    pub key_env: String,
    /// api: limit for one answer.
    #[arg(long, default_value_t = 16_000)]
    pub max_tokens: u32,
    /// api: let the model run commands, unconfined, with all your rights. Without this it can
    /// run no tests: it reads your repository and the provider's, and edits yours.
    #[arg(long)]
    pub allow_commands: bool,
    /// See below.
    #[arg(last = true, value_name = "ARGS")]
    pub rest: Vec<String>,
}

#[allow(missing_docs)]
#[derive(Debug, Subcommand)]
pub enum Key {
    /// Make a new key in a new file that only you can read. Prints the public half.
    New {
        /// The file; must not exist.
        file: PathBuf,
    },
    /// Print the public half of a key.
    Show {
        /// The key file.
        file: PathBuf,
    },
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
pub struct Init {
    /// The manifest, usually space.toml.
    pub manifest: PathBuf,
    /// The directory to fill; must be missing or empty.
    #[arg(long, value_name = "DIR")]
    pub out: PathBuf,
    /// Sign with this root key, made with "mas key new", instead of a new one.
    #[arg(long, value_name = "FILE")]
    pub root_key: Option<PathBuf>,
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
pub struct Reissue {
    /// The manifest as it is now.
    pub manifest: PathBuf,
    /// The directory that "mas init" filled.
    #[arg(long, value_name = "DIR")]
    pub dir: PathBuf,
    /// The root key, if it is not in that directory.
    #[arg(long, value_name = "FILE")]
    pub root_key: Option<PathBuf>,
    /// Trust this key no longer and withdraw the token: agent-NAME, owner-NAME, merge-REALM,
    /// runner, bridge or the id of a key. If it still has a place in the manifest, it gets new ones.
    /// The id of a key that is revoked already distrusts it from an earlier revision on, and
    /// changes nothing else. May be repeated.
    #[arg(long, value_name = "WHO", requires = "from_rev")]
    pub revoke: Vec<String>,
    /// The first revision at which nothing the revoked keys signed counts. "mas info" shows
    /// the current one; 0 distrusts all they ever signed.
    #[arg(long, value_name = "REVISION", requires = "revoke")]
    pub from_rev: Option<u64>,
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
pub struct Apply {
    /// The manifest.
    pub manifest: PathBuf,
    /// Act as admin and as every owner whose files are in this directory, instead of as the
    /// one of your profile.
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// For the admin: the signed trust policy. Beside the profile if omitted.
    #[arg(long, value_name = "FILE", conflicts_with = "dir")]
    pub trust_policy: Option<PathBuf>,
    /// Take back your dependencies and realms that the manifest no longer has.
    #[arg(long)]
    pub withdraw: bool,
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
pub struct Doctor {
    /// The agent that your worker is going to drive. Only for profiles of agents.
    #[arg(long, value_enum, default_value_t = HarnessKind::Claude)]
    pub harness: HarnessKind,
    /// claude: the program. It is only asked for its version.
    #[arg(long, value_name = "PROGRAM", default_value = "claude")]
    pub claude_bin: PathBuf,
    /// api: NAME of the environment variable that holds the key.
    #[arg(long, value_name = "NAME", default_value = "ANTHROPIC_API_KEY")]
    pub key_env: String,
}

#[allow(missing_docs)]
#[derive(Debug, Subcommand)]
pub enum Ticket {
    /// Say what you want done in a realm of yours. Prints the id of the ticket.
    ///
    /// However much or little you say: the agents get the title and the text, and find out the
    /// rest. If work in other repositories turns out to be needed, it becomes part of the ticket.
    New(NewTicket),
    /// Take back a ticket of a realm of yours. What is merged already stays.
    Withdraw {
        /// The ticket, by its id or as on GitHub: acme/shop#12.
        ticket: String,
    },
    /// Where a ticket stands, with its text; or all tickets, the open ones first.
    Show {
        /// The ticket, by its id or as on GitHub: acme/shop#12.
        ticket: Option<String>,
    },
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
pub struct NewTicket {
    /// Your realm that it is about.
    #[arg(long)]
    pub realm: String,
    /// What you want, in one line.
    #[arg(long)]
    pub title: String,
    /// File with all there is to say about it; - for standard input.
    #[arg(long, value_name = "FILE")]
    pub body: Option<String>,
    /// You want an answer. Nothing is changed in any repository.
    #[arg(long)]
    pub answer: bool,
    /// Its id, for commands and commit messages. Made from the title if omitted.
    #[arg(long)]
    pub id: Option<String>,
}

/// What a kit is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum KitRole {
    /// The new behaviour is there, and with MAS_OLD_PATH=off the old one is not.
    NewShape,
    /// The old behaviour is still there.
    OldShape,
    /// The old behaviour is gone, even with MAS_OLD_PATH=on.
    Removal,
}

#[allow(missing_docs)]
#[derive(Debug, Subcommand)]
pub enum Kit {
    /// Run the tests in a directory once on your provider as it is, sign them and publish
    /// them. Runs the code in both on this machine.
    #[command(after_help = KIT)]
    Publish {
        /// The directory that has the tests and nothing else; see below.
        dir: PathBuf,
        /// Your realm, which provides the contract.
        #[arg(long)]
        realm: String,
        /// A name for "mas propose".
        #[arg(long)]
        name: String,
        /// What the kit shows.
        #[arg(long, value_enum)]
        role: KitRole,
        /// Try the kit on this checkout instead of the head of the realm's branch.
        #[arg(long, value_name = "DIR")]
        against: Option<PathBuf>,
    },
}

#[allow(missing_docs)]
#[derive(Debug, Subcommand)]
pub enum Problem {
    /// Show open problems, and what can be done about them.
    List {
        /// Only those of this ticket or contract.
        #[arg(long, value_name = "NAME", visible_alias = "ticket")]
        contract: Option<String>,
        /// Closed ones, too.
        #[arg(long)]
        all: bool,
    },
    /// Close a problem that is settled. If it says that a job of a ticket has failed, the job gets
    /// one more attempt by that.
    Close {
        /// Its number or key.
        problem: String,
        /// How it was settled. The next agent of a job that has failed gets to read it.
        #[arg(long)]
        note: Option<String>,
    },
    /// Have work go on that was given up, and close the problem that says so.
    Retry {
        /// Number or key of the problem.
        problem: String,
        /// Advice for the next agent, added to the task.
        #[arg(long)]
        note: Option<String>,
    },
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
#[command(after_help = "\
KIT is the name of a kit published with \"mas kit publish\", or its digest. An expand kit must \
pass with the old behaviour on and off, unless its role is old-shape: then only with it on. \
Write NAME@on or NAME@off for one setting.")]
pub struct Propose {
    /// JSON file {"change": TUPLE, "task": TUPLE}, for example from --draft.
    #[arg(required_unless_present = "contract", conflicts_with = "contract")]
    pub file: Option<PathBuf>,
    /// The contract to change.
    #[arg(long, requires = "new")]
    pub contract: Option<String>,
    /// File with the contract as it is to be, while old and new behaviour are both there.
    #[arg(long, value_name = "FILE", requires = "contract")]
    pub new: Option<PathBuf>,
    /// Where that file belongs in the provider's repository.
    #[arg(long, value_name = "PATH", requires = "contract")]
    pub place: Option<mas_vocab::RelPath>,
    /// Name of the new version. The file's SHA-256 if omitted.
    #[arg(long, value_name = "NAME", requires = "contract")]
    pub to: Option<String>,
    /// What changes and why. Everybody's agents get to read it.
    #[arg(long, value_name = "TEXT", requires = "contract", default_value = "")]
    pub description: String,
    /// The provider's first patch has to pass this kit. May be repeated.
    #[arg(long = "expand-kit", value_name = "KIT", requires = "contract")]
    pub expand_kits: Vec<crate::contracts::KitChoice>,
    /// The removal has to pass this kit. May be repeated.
    #[arg(long = "removal-kit", value_name = "KIT", requires = "contract")]
    pub removal_kits: Vec<String>,
    /// Go on without a removal kit, although the change could then never be finished.
    #[arg(long, requires = "contract", conflicts_with = "removal_kits")]
    pub without_removal_kit: bool,
    /// Do not propose yet, but write the proposal to this new file for you to edit.
    #[arg(long, value_name = "FILE", requires = "contract")]
    pub draft: Option<PathBuf>,
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
pub struct Delegate {
    /// Your realm.
    pub realm: String,
    /// The person who may offer patches.
    pub grantee: String,
    /// For work on this contract.
    #[arg(long)]
    pub contract: String,
    /// Files the patches may touch, as a glob such as 'src/**'. May be repeated.
    #[arg(
        long = "path",
        required_unless_present = "manifest",
        value_name = "GLOB"
    )]
    pub paths: Vec<String>,
    /// Take the globs from the source_paths of the realm in this manifest.
    #[arg(long, value_name = "FILE", conflicts_with = "paths")]
    pub manifest: Option<PathBuf>,
    /// How long the permission lasts.
    #[arg(long = "for", default_value = "30d", value_name = "DURATION")]
    pub lifetime: Span,
}

#[allow(missing_docs)]
#[derive(Debug, Subcommand)]
pub enum Evidence {
    /// Write everything behind the merges for a ticket or a contract to one file.
    Export {
        /// The ticket, by its id or as on GitHub, such as acme/shop#12, or the contract.
        #[arg(value_name = "NAME")]
        contract: String,
        /// The file to write; - for standard output.
        #[arg(short, long, value_name = "FILE")]
        output: PathBuf,
    },
    /// Check such a file with nothing but the root public key.
    Verify {
        /// The file.
        file: PathBuf,
        /// The root public key: hexadecimal, or JSON {"public": "<hex>"}. Get it from
        /// somebody you trust, not from whoever gave you the bundle.
        #[arg(long, value_name = "FILE")]
        root: PathBuf,
    },
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
pub struct Pattern {
    /// Kind of tuple.
    pub kind: String,
    /// Conditions, see below.
    #[arg(value_name = "FIELDS")]
    pub fields: Vec<String>,
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
pub struct Claim {
    /// The tuple's id.
    pub id: u64,
    /// The fence that the claim gave you.
    pub fence: u64,
}

#[allow(missing_docs)]
#[derive(Debug, Args)]
pub struct Out {
    /// Kind of tuple.
    pub kind: String,
    /// The matchable fields.
    #[arg(value_name = "FIELDS")]
    pub fields: Vec<String>,
    /// The payload as a JSON object, or @FILE to read it from a file (@- for standard
    /// input).
    #[arg(long, value_name = "JSON")]
    pub payload: Option<String>,
    /// Key that keeps the space from holding this twice. Kinds of the vocabulary have their
    /// own.
    #[arg(long, value_name = "KEY")]
    pub dedup: Option<String>,
    /// Remove the tuple after this time.
    #[arg(long, value_name = "DURATION")]
    pub ttl: Option<Span>,
    /// Give the tuple up after this many failed attempts.
    #[arg(long)]
    pub max_attempts: Option<u32>,
    /// Do not check a tuple of the vocabulary's kinds. Nobody will be able to read it.
    #[arg(long)]
    pub unchecked: bool,
}

#[allow(missing_docs)]
#[derive(Debug, Subcommand)]
pub enum Blob {
    /// Store a file and print its digest.
    Put {
        /// The file; - for standard input.
        file: String,
    },
    /// Fetch a blob. Its digest is checked.
    Get {
        /// sha256:<hex>.
        digest: String,
        /// The file to write; - for standard output.
        #[arg(short, long, default_value = "-", value_name = "FILE")]
        output: PathBuf,
    },
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use crate::setup::Manifest;

    #[test]
    fn the_example_in_the_help_is_a_manifest() {
        let example = super::MANIFEST.rsplit_once("\n\n").unwrap().1;
        let key = |seed| mas_trust::KeyPair::from_seed([seed; 32]).public().to_hex();
        let owner = example.replacen("<64 hex digits>", &key(1), 1);
        let example = owner.replace("<64 hex digits>", &key(2));
        let manifest = Manifest::parse(&example).unwrap();
        assert_eq!(manifest.realms.len(), 4);
        // Both of the keys that people make themselves.
        let ben = &manifest.people[1];
        assert!(ben.owner_key.is_some() && ben.agent_key.is_some());
        assert_eq!(manifest.warnings(), Vec::<String>::new());
        let repositories = manifest.repositories();
        assert_eq!(repositories["catalog"], "acme/catalog");
        assert_eq!(repositories["shop"], "acme/shop");
        // Those that say so have the default, which the comment beside them claims.
        let usual = Manifest::parse(
            &example
                .replace("  label =", "# ")
                .replace("  answer_label =", "# "),
        );
        assert_eq!(usual.unwrap().github, manifest.github);
        // Without the part about contracts it is one, too.
        let (tickets, _) = example.split_once("  # From here on").unwrap();
        assert_eq!(Manifest::parse(tickets).unwrap().realms.len(), 2);
    }

    #[test]
    fn the_help_says_what_an_agent_may_do_and_it_can_run_the_tests() {
        let args = crate::actors::DEFAULT_CLAUDE_ARGS;
        for option in args.iter().filter(|arg| arg.starts_with("--")) {
            assert!(super::WORKER.contains(option), "{option}");
        }
        let tools = args[args.len() - 1];
        assert!(super::WORKER.contains(tools), "{tools}");
        assert!(tools.contains(&format!("Bash(../{}:*)", mas_go::CHECK)));
    }

    #[test]
    fn the_help_on_the_demo_is_about_both_stories() {
        let mut all = super::Cli::command();
        let help = all.render_long_help().to_string();
        let demo = all.find_subcommand_mut("demo").unwrap();
        let of_demo = demo.render_long_help().to_string();
        for says in ["ticket", "contract"] {
            let line = help.lines().skip_while(|l| !l.starts_with("  demo"));
            let line: String = line.take_while(|l| !l.is_empty()).collect();
            assert!(line.contains(says), "{line}");
        }
        assert!(of_demo.contains("For the story contract, a Kubernetes operator"));
    }

    #[test]
    fn the_command_line_is_consistent() {
        super::Cli::command().debug_assert();
    }
}
