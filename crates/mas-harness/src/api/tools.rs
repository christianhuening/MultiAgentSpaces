//! The tools offered to the model. Every error is text for the model to react to.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use cap_std::fs::Dir;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::process::Command;
use tokio::time::Instant;

use super::{ApiConfig, CommandAccess, WORKSPACE_PLACEHOLDER};
use crate::cli::env::{is_space_variable, leads_to_cluster};
use crate::process::{read_chunk, ProcessGroup};
use crate::redact::Secrets;
use crate::run_mark::RunMark;
use crate::{HarnessError, HarnessEvent, Work};

pub(super) const FINISH: &str = "finish";
const RUN_COMMAND: &str = "run_command";

/// How long to wait for output that a detached process may still write.
const DRAIN: Duration = Duration::from_millis(500);

/// How long the end of a run waits for a file operation that is under way. Only a broken
/// file system takes longer.
const SETTLE: Duration = Duration::from_secs(30);

/// `Err` is reported to the model with `is_error`.
type ToolResult = Result<String, String>;

/// `finish` is offered as fits the work.
fn all_definitions(readable: &[&str], work: Work) -> Value {
    let root = "Path relative to the workspace root";
    let path = json!({"type": "string", "description": root});
    let to_read = match readable {
        [] => path.clone(),
        dirs => {
            let dirs = dirs.join(", ");
            let more = format!("{root}. Can also lie in {dirs}");
            json!({"type": "string", "description": more})
        }
    };
    json!([
        {
            "name": "read_file",
            "description": "Read a UTF-8 text file. Long files are cut off; if there is a \
                            run_command tool, use it (for example sed -n) to read a part.",
            "input_schema": {
                "type": "object",
                "properties": {"path": to_read},
                "required": ["path"]
            }
        },
        {
            "name": "write_file",
            "description": "Create a text file or replace its whole content. Missing parent \
                            directories are created.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": path,
                    "content": {"type": "string", "description": "The complete new content"}
                },
                "required": ["path", "content"]
            }
        },
        {
            "name": "list_dir",
            "description": "List the entries of a directory. Names of directories end in a \
                            slash. Use \".\" for the workspace root.",
            "input_schema": {
                "type": "object",
                "properties": {"path": to_read},
                "required": ["path"]
            }
        },
        {
            "name": RUN_COMMAND,
            "description": "Run a shell command in the workspace root and return its exit \
                            status and output (stdout and stderr interleaved; the middle of \
                            long output is cut out). Each call is a new shell without a \
                            terminal, and background processes are killed when it ends.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Command line for sh -c"},
                    "timeout_seconds": {
                        "type": "integer",
                        "description": "Kill the command after this time"
                    }
                },
                "required": ["command"]
            }
        },
        {
            "name": FINISH,
            "description": "End the session. Call it once, when the work is complete or \
                            cannot be completed.",
            "input_schema": finish_input(work)
        }
    ])
}

fn finish_input(work: Work) -> Value {
    let summary = |what: &str| json!({"type": "string", "description": what});
    let report = |what: &str| {
        json!({
            "type": "object",
            "properties": {"summary": summary(what)},
            "required": ["summary"]
        })
    };
    match work {
        Work::Change => json!({
            "type": "object",
            "properties": {
                "status": {
                    "type": "string",
                    "enum": ["completed", "blocked"],
                    "description": "blocked: the objective was not reached"
                },
                "summary": summary("What was changed, or what is in the way")
            },
            "required": ["status", "summary"]
        }),
        // How the work has ended is for the report to say, which whoever reads it has described
        // in the brief.
        Work::Ticket => report("What you did, or what is in the way"),
        Work::Question => report("The answer itself, all of it, or what is in the way of one"),
    }
}

/// The terminal event a `finish` call asks for.
pub(super) fn finish(input: &Value, work: Work) -> Result<HarnessEvent, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Status {
        Completed,
        Blocked,
    }
    #[derive(Deserialize)]
    struct Input {
        status: Status,
        summary: String,
    }
    #[derive(Deserialize)]
    struct Report {
        summary: String,
    }
    if work != Work::Change {
        // Also if the model gives a status all the same: a failed run would lose its report.
        let Report { summary } = parse(input)?;
        return Ok(HarnessEvent::Done { summary });
    }
    let Input { status, summary } = parse(input)?;
    Ok(match status {
        Status::Completed => HarnessEvent::Done { summary },
        Status::Blocked => HarnessEvent::failed(format!("the agent gave up: {summary}")),
    })
}

fn parse<T: DeserializeOwned>(input: &Value) -> Result<T, String> {
    T::deserialize(input).map_err(|error| format!("invalid input: {error}"))
}

/// The tools of one run.
pub(super) struct Toolbox {
    /// Handle through which all file access goes; it cannot be left, not even through
    /// symlinks that are changed while a call is running.
    root: Arc<Dir>,
    /// The same for what may be read outside, by the path that leads there.
    readable: Vec<(String, Arc<Dir>)>,
    workspace: PathBuf,
    hidden_env: Vec<OsString>,
    /// Those of the brief.
    env: BTreeMap<String, String>,
    command_timeout: Duration,
    max_output: usize,
    /// What precedes `sh -c <command>`, or `None` if commands are not allowed.
    wrapper: Option<Vec<OsString>>,
    secrets: Secrets,
    /// Shared by all commands of the run.
    mark: RunMark,
    /// Held by a file operation, which goes on even if nobody waits for its result.
    busy: Arc<tokio::sync::Mutex<()>>,
}

impl Toolbox {
    pub(super) fn open(
        workspace: &Path,
        config: &ApiConfig,
        env: BTreeMap<String, String>,
        secrets: Secrets,
    ) -> Result<Self, HarnessError> {
        let wrapper = match &config.commands {
            CommandAccess::Disabled => None,
            CommandAccess::Unconfined => Some(Vec::new()),
            CommandAccess::Wrapped(argv) if argv.is_empty() => {
                return Err(HarnessError::Config("the command wrapper is empty".into()));
            }
            CommandAccess::Wrapped(argv) => {
                // The wrapper may resolve the path from somewhere else.
                let absolute =
                    std::path::absolute(workspace).map_err(|source| HarnessError::Workspace {
                        path: workspace.to_owned(),
                        source,
                    })?;
                let fill = |arg: &String| match arg.as_str() {
                    WORKSPACE_PLACEHOLDER => absolute.clone().into_os_string(),
                    arg => arg.into(),
                };
                Some(argv.iter().map(fill).collect())
            }
        };
        let root =
            Dir::open_ambient_dir(workspace, cap_std::ambient_authority()).map_err(|source| {
                HarnessError::Workspace {
                    path: workspace.to_owned(),
                    source,
                }
            })?;
        let mut readable = Vec::new();
        for path in &config.readable {
            let dir = workspace.join(path);
            match Dir::open_ambient_dir(&dir, cap_std::ambient_authority()) {
                Ok(dir) => readable.push((path.clone(), Arc::new(dir))),
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => return Err(HarnessError::Workspace { path: dir, source }),
            }
        }
        Ok(Self {
            root: Arc::new(root),
            readable,
            workspace: workspace.to_owned(),
            hidden_env: std::env::vars_os()
                .map(|(name, _)| name)
                .filter(|name| {
                    let name = name.to_string_lossy();
                    name == config.api_key_env
                        || is_space_variable(&name)
                        || leads_to_cluster(&name)
                        || looks_secret(&name)
                })
                .collect(),
            env,
            command_timeout: config.command_timeout,
            max_output: config.max_tool_output,
            wrapper,
            secrets,
            mark: RunMark::new(),
            busy: Arc::default(),
        })
    }

    /// The tool list of a request. `run_command` is offered only if it can be used, and of the
    /// directories outside the workspace only those are named that are there.
    pub(super) fn definitions(&self, work: Work) -> Value {
        let readable: Vec<_> = self
            .readable
            .iter()
            .map(|(path, _)| path.as_str())
            .collect();
        let mut tools = all_definitions(&readable, work);
        if let (None, Some(tools)) = (&self.wrapper, tools.as_array_mut()) {
            tools.retain(|tool| tool["name"] != RUN_COMMAND);
        }
        tools
    }

    /// Ends what is still going on after [`Self::call`] was abandoned: kills commands and
    /// waits for a file operation that has begun, as it cannot be interrupted.
    pub(super) async fn settle(&self) {
        self.mark.kill_all().await;
        let _ = tokio::time::timeout(SETTLE, self.busy.lock()).await;
    }

    async fn blocking(&self, work: impl FnOnce() -> ToolResult + Send + 'static) -> ToolResult {
        let busy = Arc::clone(&self.busy).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _busy = busy;
            work()
        })
        .await
        .unwrap_or_else(|error| Err(format!("tool failed: {error}")))
    }

    /// Runs a tool. The API key is masked in what it returns.
    pub(super) async fn call(&self, name: &str, input: &Value) -> ToolResult {
        match self.dispatch(name, input).await {
            Ok(text) => Ok(self.secrets.mask(&text)),
            Err(text) => Err(self.secrets.mask(&text)),
        }
    }

    async fn dispatch(&self, name: &str, input: &Value) -> ToolResult {
        #[derive(Deserialize)]
        struct PathInput {
            path: String,
        }
        #[derive(Deserialize)]
        struct WriteInput {
            path: String,
            content: String,
        }
        #[derive(Deserialize)]
        struct CommandInput {
            command: String,
            timeout_seconds: Option<u64>,
        }
        let root = Arc::clone(&self.root);
        let max = self.max_output;
        match name {
            "read_file" => {
                let (root, path) = self.to_read(&parse::<PathInput>(input)?.path)?;
                let secrets = self.secrets.clone();
                self.blocking(move || read_file(&root, &path, max, &secrets))
                    .await
            }
            "write_file" => {
                let WriteInput { path, content } = parse(input)?;
                let path = confined(&path)?;
                self.blocking(move || write_file(&root, &path, &content))
                    .await
            }
            "list_dir" => {
                let (root, path) = self.to_read(&parse::<PathInput>(input)?.path)?;
                let secrets = self.secrets.clone();
                self.blocking(move || list_dir(&root, &path, max, &secrets))
                    .await
            }
            RUN_COMMAND => {
                let CommandInput {
                    command,
                    timeout_seconds,
                } = parse(input)?;
                let timeout = timeout_seconds
                    .map_or(self.command_timeout, Duration::from_secs)
                    .min(self.command_timeout);
                self.run_command(&command, timeout).await
            }
            _ => Err(format!("there is no tool named {name:?}")),
        }
    }

    /// The directory that a path to be read lies in, and the rest of the path.
    fn to_read(&self, path: &str) -> Result<(Arc<Dir>, PathBuf), String> {
        for (prefix, dir) in &self.readable {
            if let Ok(rest) = Path::new(path).strip_prefix(prefix) {
                let rest = rest.to_str().filter(|rest| !rest.is_empty()).unwrap_or(".");
                return Ok((Arc::clone(dir), confined(rest)?));
            }
        }
        let path = confined(path).map_err(|refused| match self.readable.as_slice() {
            [] => refused,
            [(dir, _), ..] => format!("{refused}, or one that begins with {dir}"),
        })?;
        Ok((Arc::clone(&self.root), path))
    }

    async fn run_command(&self, line: &str, timeout: Duration) -> ToolResult {
        let Some(wrapper) = &self.wrapper else {
            return Err("commands are not available in this session".into());
        };
        let mut argv = wrapper.iter().cloned().chain(["sh".into()]);
        let mut command = Command::new(argv.next().unwrap_or_default());
        command
            .args(argv)
            .args(["-c", line])
            .current_dir(&self.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in &self.hidden_env {
            command.env_remove(name);
        }
        command.envs(&self.env);
        let (mut child, mut group) = ProcessGroup::spawn(&mut command, &self.mark)
            .map_err(|error| format!("cannot start the shell: {error}"))?;
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let mut output = Clipped::new(self.max_output);
        let (mut out_chunk, mut err_chunk) = (vec![0; 8192], vec![0; 8192]);
        let mut status = None;
        let mut until = Instant::now() + timeout;

        while stdout.is_some() || stderr.is_some() || status.is_none() {
            tokio::select! {
                read = read_chunk(&mut stdout, &mut out_chunk), if stdout.is_some() => match read {
                    Ok(n) if n > 0 => output.push(&out_chunk[..n]),
                    _ => stdout = None,
                },
                read = read_chunk(&mut stderr, &mut err_chunk), if stderr.is_some() => match read {
                    Ok(n) if n > 0 => output.push(&err_chunk[..n]),
                    _ => stderr = None,
                },
                exit = child.wait(), if status.is_none() => {
                    status = Some(exit.map_err(|error| format!("lost the command: {error}"))?);
                    group.finish().await;
                    until = Instant::now() + DRAIN;
                }
                () = tokio::time::sleep_until(until) => break,
            }
        }
        match status {
            Some(status) => Ok(format!("{status}\n{}", output.text(&self.secrets))),
            None => {
                group.finish().await;
                // Unless it has left the group, it is gone already.
                let _ = child.start_kill();
                let _ = child.wait().await;
                Err(format!(
                    "killed after {timeout:?}\n{}",
                    output.text(&self.secrets)
                ))
            }
        }
    }
}

/// Accepts only paths that stay below the root by their form. Symlinks are dealt with by
/// [`Dir`].
fn confined(path: &str) -> Result<PathBuf, String> {
    let inside = Path::new(path)
        .components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    if path.is_empty() || !inside {
        return Err(format!(
            "{path:?} refused: use a path relative to the workspace root, without \"..\""
        ));
    }
    Ok(PathBuf::from(path))
}

fn read_file(root: &Dir, path: &Path, max: usize, secrets: &Secrets) -> ToolResult {
    let error = |error| format!("cannot read {}: {error}", path.display());
    // Checked first, because opening a FIFO would block.
    if !root.metadata(path).map_err(error)?.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    let file = root.open(path).map_err(error)?;
    let mut bytes = Vec::new();
    file.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    let cut = bytes.len() > max;
    bytes.truncate(max);
    if cut {
        bytes.truncate(bytes.len() - secrets.cut_at_end(&bytes));
    }
    match String::from_utf8(bytes) {
        Ok(text) if cut => Ok(format!(
            "{text}\n[file continues, cut off after {max} bytes]"
        )),
        Ok(text) => Ok(text),
        // The cut may have split a character.
        Err(error) if cut && error.utf8_error().error_len().is_none() => Ok(format!(
            "{}\n[file continues, cut off after {max} bytes]",
            String::from_utf8_lossy(&error.as_bytes()[..error.utf8_error().valid_up_to()])
        )),
        Err(_) => Err(format!("{} is not UTF-8 text", path.display())),
    }
}

fn write_file(root: &Dir, path: &Path, content: &str) -> ToolResult {
    let error = |error| format!("cannot write {}: {error}", path.display());
    if root.metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Err(format!("{} is not a file", path.display()));
    }
    if let Some(parent) = path.parent().filter(|parent| *parent != Path::new("")) {
        root.create_dir_all(parent).map_err(error)?;
    }
    root.write(path, content).map_err(error)?;
    Ok(format!(
        "wrote {} bytes to {}",
        content.len(),
        path.display()
    ))
}

fn list_dir(root: &Dir, path: &Path, max: usize, secrets: &Secrets) -> ToolResult {
    let error = |error| format!("cannot list {}: {error}", path.display());
    let mut names = Vec::new();
    for entry in root.read_dir(path).map_err(error)? {
        let entry = entry.map_err(error)?;
        let mut name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().map_err(error)?.is_dir() {
            name.push('/');
        }
        names.push(name);
    }
    if names.is_empty() {
        return Ok("(empty)".into());
    }
    names.sort();
    let mut output = Clipped::new(max);
    output.push(names.join("\n").as_bytes());
    Ok(output.text(secrets))
}

/// Whether a variable probably holds a credential that a command has no need for.
fn looks_secret(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "APIKEY",
    ]
    .iter()
    .any(|word| name.contains(word))
        || name.ends_with("_KEY")
        || name.contains("_KEY_")
}

/// Keeps the beginning and the end of long output.
struct Clipped {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    half: usize,
    dropped: usize,
}

impl Clipped {
    fn new(max: usize) -> Self {
        Self {
            head: Vec::new(),
            tail: VecDeque::new(),
            half: max / 2,
            dropped: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let room = (self.half - self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..room]);
        self.tail.extend(&bytes[room..]);
        let excess = self.tail.len().saturating_sub(self.half);
        self.tail.drain(..excess);
        self.dropped += excess;
    }

    /// The text, without the remains of a secret that was cut in two.
    fn text(mut self, secrets: &Secrets) -> String {
        let mut bytes = self.head;
        if self.dropped > 0 {
            bytes.truncate(bytes.len() - secrets.cut_at_end(&bytes));
            let rest = secrets.cut_at_start(self.tail.make_contiguous());
            self.tail.drain(..rest);
            bytes.extend(format!("\n[{} bytes cut out]\n", self.dropped).bytes());
        }
        bytes.extend(self.tail);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "supersecret";

    fn toolbox(dir: &Path) -> Toolbox {
        toolbox_with(dir, CommandAccess::Unconfined).unwrap()
    }

    fn toolbox_with(dir: &Path, commands: CommandAccess) -> Result<Toolbox, HarnessError> {
        let mut config = ApiConfig::new("m", "http://localhost", 1, "K");
        config.commands = commands;
        config.max_tool_output = 100;
        config.command_timeout = Duration::from_secs(20);
        Toolbox::open(dir, &config, BTreeMap::new(), Secrets::new(SECRET))
    }

    #[tokio::test]
    async fn files_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let tools = toolbox(dir.path());
        let write = json!({"path": "a/b.txt", "content": "hi"});
        tools.call("write_file", &write).await.unwrap();
        let read = |path: &str| json!({ "path": path });
        assert_eq!(
            tools.call("read_file", &read("./a/b.txt")).await.unwrap(),
            "hi"
        );
        assert_eq!(tools.call("list_dir", &read(".")).await.unwrap(), "a/");
        assert!(tools.call("read_file", &read("a")).await.is_err());
        assert!(tools.call("read_file", &json!({})).await.is_err());
        assert!(tools.call("nope", &json!({})).await.is_err());

        std::fs::write(dir.path().join("long"), "é".repeat(100)).unwrap();
        let long = tools.call("read_file", &read("long")).await.unwrap();
        assert!(long.contains("cut off"), "{long}");
        std::fs::write(dir.path().join("binary"), [0xff, 0xfe]).unwrap();
        assert!(tools.call("read_file", &read("binary")).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nothing_outside_the_workspace_is_reachable() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, "secret").unwrap();
        let dir = tempfile::tempdir().unwrap();
        symlink(outside.path(), dir.path().join("dir_link")).unwrap();
        symlink(&secret, dir.path().join("file_link")).unwrap();
        symlink(outside.path().join("new"), dir.path().join("dangling")).unwrap();
        std::fs::write(dir.path().join("inside"), "ok").unwrap();
        symlink("inside", dir.path().join("inner_link")).unwrap();
        let tools = toolbox(dir.path());

        for path in [
            "",
            "..",
            "../x",
            "a/../../x",
            "a/../inside",
            secret.to_str().unwrap(),
            "file_link",
            "dir_link/secret",
            "dir_link/new",
            "dangling",
        ] {
            for tool in ["read_file", "write_file", "list_dir"] {
                let input = json!({"path": path, "content": "overwritten"});
                let result = tools.call(tool, &input).await;
                assert!(result.is_err(), "{tool} {path:?}: {result:?}");
            }
        }
        assert!(tools
            .call("list_dir", &json!({"path": "dir_link"}))
            .await
            .is_err());
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "secret");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
        // A link that stays inside is fine.
        assert_eq!(
            tools
                .call("read_file", &json!({"path": "inner_link"}))
                .await
                .unwrap(),
            "ok"
        );
    }

    /// The provider's code beside a consumer's checkout, for one.
    #[tokio::test]
    async fn what_is_readable_outside_can_be_read_but_not_changed() {
        let temp = tempfile::tempdir().unwrap();
        let (workspace, beside) = (temp.path().join("workspace"), temp.path().join("fixture"));
        for dir in [&workspace, &beside.join("prices")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(beside.join("prices/api.py"), format!("cents # {SECRET}")).unwrap();
        std::fs::write(temp.path().join("other"), "other").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../other", beside.join("link")).unwrap();
        let mut config = ApiConfig::new("m", "http://127.0.0.1:1", 1, "KEY");
        config.readable = vec!["../fixture".into(), "../not-there".into()];
        let tools =
            Toolbox::open(&workspace, &config, BTreeMap::new(), Secrets::new(SECRET)).unwrap();

        let read = |path: &str| json!({ "path": path });
        let listed = tools.call("list_dir", &read("../fixture")).await;
        assert!(listed.unwrap().contains("prices/"));
        let file = read("../fixture/prices/api.py");
        let text = tools.call("read_file", &file).await.unwrap();
        assert!(
            text.starts_with("cents # ") && !text.contains(SECRET),
            "{text}"
        );

        for path in [
            "../fixture/../other",
            "../fixture/link",
            "../fixture2",
            "../other",
            "..",
        ] {
            for tool in ["read_file", "list_dir"] {
                let result = tools.call(tool, &read(path)).await;
                assert!(result.is_err(), "{tool} {path}: {result:?}");
            }
        }
        let refused = tools.call("read_file", &read("../other")).await;
        assert!(refused.unwrap_err().contains("../fixture"));
        for path in ["../fixture/prices/api.py", "../fixture/new"] {
            let write = json!({"path": path, "content": "x"});
            assert!(tools.call("write_file", &write).await.is_err(), "{path}");
        }
        assert!(!beside.join("new").exists());

        let shown = |config: &ApiConfig| {
            let secrets = Secrets::new(SECRET);
            let tools = Toolbox::open(&workspace, config, BTreeMap::new(), secrets).unwrap();
            tools.definitions(Work::Change).to_string()
        };
        let with_fixture = shown(&config);
        assert!(with_fixture.contains("../fixture"), "{with_fixture}");
        // Nobody is sent to look for what is not there, as in work for a ticket.
        std::fs::remove_dir_all(&beside).unwrap();
        assert!(!shown(&config).contains("fixture"));
        config.readable.clear();
        assert!(!shown(&config).contains("fixture"));
    }

    #[tokio::test]
    async fn commands_report_status_and_clip_output() {
        let dir = tempfile::tempdir().unwrap();
        let tools = toolbox(dir.path());
        let run = |command: &str| json!({ "command": command });
        let output = tools
            .call(
                "run_command",
                &run("pwd >where; echo out; echo err >&2; exit 3"),
            )
            .await
            .unwrap();
        assert!(output.starts_with("exit status: 3\n"), "{output}");
        assert!(output.contains("out\n") && output.contains("err\n"));
        assert!(dir.path().join("where").exists());

        let long = tools
            .call("run_command", &run("echo start; seq 1000; echo end"))
            .await
            .unwrap();
        assert!(long.contains("start") && long.contains("cut out") && long.ends_with("end\n"));
        assert!(long.len() < 200);
    }

    /// Whether the process whose id a command wrote to `file` still runs.
    #[cfg(unix)]
    fn is_alive(dir: &Path, file: &str) -> bool {
        let pid = std::fs::read_to_string(dir.join(file)).unwrap();
        let output = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid.trim()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        !state.is_empty() && !state.starts_with('Z')
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slow_and_background_commands_are_killed() {
        let dir = tempfile::tempdir().unwrap();
        let tools = toolbox(dir.path());
        let started = std::time::Instant::now();
        let slow = json!({"command": "echo begun; sleep 30 & echo $! > slow; wait",
                          "timeout_seconds": 1});
        let error = tools.call("run_command", &slow).await.unwrap_err();
        assert!(
            error.contains("killed") && error.contains("begun"),
            "{error}"
        );
        assert!(!is_alive(dir.path(), "slow"));
        let background = json!({"command": "sleep 30 & echo $! > background; echo ok"});
        assert!(tools.call("run_command", &background).await.is_ok());
        assert!(!is_alive(dir.path(), "background"));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn detached_commands_are_killed() {
        let dir = tempfile::tempdir().unwrap();
        let tools = toolbox(dir.path());
        let detach = json!({"command": "setsid sh -c 'echo $$ > pid; sleep 30; true' & \
                                        while [ ! -s pid ]; do sleep 0.01; done"});
        tools.call("run_command", &detach).await.unwrap();
        assert!(!is_alive(dir.path(), "pid"));
    }

    #[tokio::test]
    async fn an_abandoned_file_operation_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let tools = toolbox(dir.path());
        let file = dir.path().join("late");
        let write = file.clone();
        let call = tools.blocking(move || {
            std::thread::sleep(Duration::from_millis(400));
            std::fs::write(write, "x").unwrap();
            Ok(String::new())
        });
        let abandoned = tokio::time::timeout(Duration::from_millis(50), call).await;
        assert!(abandoned.is_err() && !file.exists());
        tools.settle().await;
        assert!(file.exists(), "it would have been written later");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn commands_need_permission_and_can_be_wrapped() {
        let names = |access: &CommandAccess| {
            let dir = tempfile::tempdir().unwrap();
            let tools = toolbox_with(dir.path(), access.clone()).unwrap();
            let tools = tools.definitions(Work::Change);
            let names = tools.as_array().unwrap().iter();
            names
                .map(|tool| tool["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&CommandAccess::Disabled),
            ["read_file", "write_file", "list_dir", "finish"]
        );
        assert_eq!(names(&CommandAccess::Unconfined).len(), 5);

        let dir = tempfile::tempdir().unwrap();
        let command = json!({"command": "echo ran > ran"});
        let tools = toolbox_with(dir.path(), CommandAccess::Disabled).unwrap();
        assert!(tools.call("run_command", &command).await.is_err());
        assert!(!dir.path().join("ran").exists());

        // A wrapper that records its arguments and then runs them.
        let script = "printf '%s\\n' \"$@\" > argv; shift; exec \"$@\"";
        let wrapper = ["sh", "-c", script, "wrapper", WORKSPACE_PLACEHOLDER];
        let wrapper = CommandAccess::Wrapped(wrapper.map(String::from).to_vec());
        let tools = toolbox_with(dir.path(), wrapper).unwrap();
        tools.call("run_command", &command).await.unwrap();
        assert!(dir.path().join("ran").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("argv")).unwrap(),
            format!("{}\nsh\n-c\necho ran > ran\n", dir.path().display())
        );
        assert!(toolbox_with(dir.path(), CommandAccess::Wrapped(vec![])).is_err());
    }

    #[tokio::test]
    async fn the_key_is_masked_even_if_cut() {
        let dir = tempfile::tempdir().unwrap();
        let tools = toolbox(dir.path());
        let call = |tool: &'static str, input: Value| {
            let tools = &tools;
            async move { tools.call(tool, &input).await.unwrap() }
        };
        std::fs::write(dir.path().join("env"), "K=supersecret, sk-folding-cube").unwrap();
        assert_eq!(
            call("read_file", json!({"path": "env"})).await,
            "K=[redacted], sk-folding-cube",
            "other text stays as it is, since the agent may write it back"
        );
        // Files are cut after 100 bytes, output is cut between bytes 50 and len - 50.
        let line = format!("{}supersecret", "x".repeat(94));
        std::fs::write(dir.path().join("cut"), line).unwrap();
        let text = call("read_file", json!({"path": "cut"})).await;
        assert!(!text.contains("super"), "{text}");
        let both = format!(
            "{}supersecret{}supersecret{}",
            "x".repeat(44),
            "y".repeat(100),
            "z".repeat(44)
        );
        std::fs::write(dir.path().join("both"), both).unwrap();
        let text = call("run_command", json!({"command": "cat both"})).await;
        assert!(text.contains("cut out"), "{text}");
        assert!(
            !text.contains("super") && !text.contains("secret"),
            "{text}"
        );
    }

    #[test]
    fn secret_names() {
        for name in [
            "ANTHROPIC_API_KEY",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "DB_PASSWORD",
        ] {
            assert!(looks_secret(name), "{name}");
        }
        for name in ["PATH", "HOME", "CARGO_HOME", "KEYBOARD"] {
            assert!(!looks_secret(name), "{name}");
        }
    }

    #[test]
    fn giving_up_a_change_is_a_failure() {
        let finish = |input: Value| finish(&input, Work::Change);
        assert_eq!(
            finish(json!({"status": "completed", "summary": "s"})),
            Ok(HarnessEvent::Done {
                summary: "s".into()
            })
        );
        assert!(matches!(
            finish(json!({"status": "blocked", "summary": "s"})),
            Ok(HarnessEvent::Failed { .. })
        ));
        assert!(finish(json!({"summary": "s"})).is_err());
    }

    /// What is in the way stands in the report, which nobody reads after a run that has failed.
    #[test]
    fn work_for_a_ticket_ends_with_a_report() {
        for work in [Work::Ticket, Work::Question] {
            for input in [
                json!({"summary": "s"}),
                json!({"status": "blocked", "summary": "s"}),
            ] {
                let summary = "s".into();
                assert_eq!(finish(&input, work), Ok(HarnessEvent::Done { summary }));
            }
            assert!(finish(&json!({"status": "completed"}), work).is_err());
            let asked = finish_input(work);
            assert_eq!(asked["required"], json!(["summary"]));
            assert_eq!(asked["properties"].as_object().unwrap().len(), 1);
        }
        let asked = finish_input(Work::Question).to_string();
        assert!(asked.contains("The answer itself"), "{asked}");
    }
}
