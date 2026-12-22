// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The step model: what a flow plans and the executor runs.
//!
//! This is a subset of the design's step model (see the book's "Steps"
//! chapter): a command or an in-process function, dependencies, inputs,
//! services with run-time ports, outputs, a timeout, completion codes and a
//! verdict. Each leaf step is cached on its own (see `cache`). A step holds
//! resources while it runs: CPU threads, memory, disk space and whatever
//! else there is a limited amount of, such as licences. Cache units come
//! later.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};

use crate::tools::Tool;

/// One command-line argument or environment value.
#[derive(Clone, Debug)]
pub enum Arg {
    Lit(OsString),
    /// A port allocated when the step starts, by name.
    Port(String),
    /// The number of threads the invocation is given when the step starts,
    /// after this text: `--jobs=` gives `--jobs=8`.
    Threads(String),
}

/// The resource pool of CPU threads. Every step that runs holds at least
/// one.
pub const THREADS: &str = "threads";
/// The resource pools counted in bytes: memory, and disk space in the
/// scratch directory.
pub const MEMORY: &str = "memory";
pub const DISK: &str = "disk";

/// An amount of a resource pool, as people read it: a size for the pools
/// counted in bytes, a number for the rest.
pub fn amount(pool: &str, amount: u64) -> String {
    match pool {
        MEMORY | DISK => crate::gc::size(amount),
        _ => amount.to_string(),
    }
}

/// How many CPU threads an invocation uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Threads {
    Count(u32),
    /// As many as the machine has, or the `threads` pool if it is smaller:
    /// a parallel build. No other step runs beside it.
    All,
}

impl Arg {
    pub fn port(name: &str) -> Arg {
        Arg::Port(name.to_owned())
    }

    pub fn threads(prefix: &str) -> Arg {
        Arg::Threads(prefix.to_owned())
    }

    /// The text of the argument, given the ports the step's services have
    /// and the threads its invocation was given.
    pub fn resolve(&self, ports: &HashMap<String, u16>, threads: u64) -> Result<OsString> {
        match self {
            Arg::Lit(s) => Ok(s.clone()),
            Arg::Threads(prefix) => Ok(format!("{prefix}{threads}").into()),
            Arg::Port(name) => ports
                .get(name)
                .map(|p| p.to_string().into())
                .ok_or_else(|| anyhow!("no service declares port `{name}`")),
        }
    }
}

impl fmt::Display for Arg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Arg::Lit(s) => write!(f, "{}", shell_quote(s)),
            Arg::Port(name) => write!(f, "<port:{name}>"),
            Arg::Threads(prefix) => write!(f, "{prefix}<threads>"),
        }
    }
}

fn shell_quote(s: &OsStr) -> String {
    let s = s.to_string_lossy();
    let safe = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=+:,@%".contains(c));
    if safe {
        s.into_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

macro_rules! arg_from {
    ($($t:ty),*) => {$(
        impl From<$t> for Arg {
            fn from(v: $t) -> Arg {
                Arg::Lit(OsString::from(v))
            }
        }
    )*};
}
arg_from!(&str, String, &String, OsString, PathBuf);

impl From<&Path> for Arg {
    fn from(v: &Path) -> Arg {
        Arg::Lit(v.as_os_str().to_owned())
    }
}

impl From<&PathBuf> for Arg {
    fn from(v: &PathBuf) -> Arg {
        Arg::Lit(v.as_os_str().to_owned())
    }
}

/// Something the executor does just before starting a process.
#[derive(Clone, Debug)]
pub enum Stage {
    Mkdir(PathBuf),
    /// Symlink `link` to `target`.
    Symlink {
        target: PathBuf,
        link: PathBuf,
    },
    /// Copy a source tree into the step's directory, so a build that writes
    /// next to its sources leaves the repo alone. Only the files git would
    /// track are copied: build products left in the tree are not.
    CopyTree {
        from: PathBuf,
        to: PathBuf,
    },
}

/// An environment variable worked out on the host when the process starts,
/// to adapt the tool to the machine it runs on. The value is never part of
/// the cache key, because it must not change the result; only the request
/// is.
#[derive(Clone, Debug)]
pub enum HostEnv {
    /// Put the directories that exist in front of a path-list variable.
    PrependDirs { var: String, dirs: Vec<PathBuf> },
    /// Put the absolute path a command prints in front of a path-list
    /// variable. Nothing is set if the command fails or prints anything
    /// else.
    PrependOutput { var: String, command: Vec<String> },
}

/// A tool an invocation uses.
#[derive(Clone)]
pub struct ToolRef(pub Arc<dyn Tool>);

impl fmt::Debug for ToolRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.name())
    }
}

/// The tool-specific half of a step: one program and its arguments, run
/// without a shell.
#[derive(Clone, Debug)]
pub struct Invocation {
    pub program: PathBuf,
    pub args: Vec<Arg>,
    pub env: Vec<(String, Arg)>,
    /// Working directory. Defaults to the step's directory.
    pub cwd: Option<PathBuf>,
    pub stage: Vec<Stage>,
    /// Programs the command runs itself, by name, such as the compiler a
    /// Makefile calls. Prechecked on `PATH` like `program`.
    pub needs: Vec<PathBuf>,
    /// Variables set from the host when the process starts. Not keyed.
    pub host_env: Vec<HostEnv>,
    /// The tools this invocation uses. The version each reports and the
    /// host variables it names are part of the cache key, so a new tool
    /// version is a miss.
    pub tools: Vec<ToolRef>,
    /// What the process holds from the scheduler's resource pools while it
    /// runs, other than threads, such as one `xcelium` licence: the pool's
    /// name and how much. It only decides when the step starts, so it is
    /// not keyed.
    pub resources: Vec<(String, u64)>,
    /// The tool resources are given and measured for, where it is not the
    /// first of `tools`: a simulator running a model it built, which needs
    /// no tool of its own to run. Not keyed.
    pub runs: Option<String>,
    /// The CPU threads the process uses. One, unless the tool module or the
    /// flow's config says otherwise. Not keyed either.
    pub threads: Threads,
    /// Conditions checked before any step of the run starts. Not keyed:
    /// they decide whether the step can run, not what it makes.
    pub prechecks: Vec<Precheck>,
}

impl Invocation {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Invocation {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            stage: Vec::new(),
            needs: Vec::new(),
            host_env: Vec::new(),
            tools: Vec::new(),
            resources: Vec::new(),
            runs: None,
            threads: Threads::Count(1),
            prechecks: Vec::new(),
        }
    }

    /// A command that needs a shell, such as a pipeline: `bash -c SCRIPT`.
    /// That it does is plain in the step, where every other command is an
    /// argument list. No flow has one yet.
    #[allow(dead_code)]
    pub fn shell(script: &str) -> Self {
        Invocation::new("bash").args(["-c", script])
    }

    /// Declare a condition checked before the run starts. See
    /// [`Invocation::prechecks`].
    pub fn precheck(mut self, check: Precheck) -> Self {
        self.prechecks.push(check);
        self
    }

    pub fn host_env(mut self, e: HostEnv) -> Self {
        self.host_env.push(e);
        self
    }

    /// Hold `count` of the pool `pool` while running. See
    /// [`Invocation::resources`].
    pub fn resource(mut self, pool: &str, count: u64) -> Self {
        self.resources.push((pool.to_owned(), count));
        self
    }

    /// Say how many threads the process uses. An [`Arg::Threads`] argument
    /// tells the tool how many it was given.
    pub fn threads(mut self, threads: Threads) -> Self {
        self.threads = threads;
        self
    }

    /// The name of the tool the invocation runs: what `runs` says, or the
    /// first it declares. Resources are given, and measured, for each tool.
    pub fn tool_name(&self) -> Option<&str> {
        self.runs
            .as_deref()
            .or_else(|| self.tools.first().map(|t| t.0.name()))
    }

    /// Say which tool the invocation runs, for resources. See
    /// [`Invocation::runs`].
    pub fn runs(mut self, tool: &str) -> Self {
        self.runs = Some(tool.to_owned());
        self
    }

    /// The threads the process is given, where `all` is as many as a step
    /// can have.
    pub fn granted(&self, all: u64) -> u64 {
        match self.threads {
            Threads::Count(n) => u64::from(n),
            Threads::All => all,
        }
    }

    /// Declare a tool the invocation uses. See [`Invocation::tools`].
    pub fn tool(mut self, tool: impl Tool + 'static) -> Self {
        self.tools.push(ToolRef(Arc::new(tool)));
        self
    }

    pub fn arg(mut self, a: impl Into<Arg>) -> Self {
        self.args.push(a.into());
        self
    }

    pub fn args<I, A>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = A>,
        A: Into<Arg>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, key: &str, value: impl Into<Arg>) -> Self {
        self.env.push((key.to_owned(), value.into()));
        self
    }

    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    pub fn stage(mut self, s: Stage) -> Self {
        self.stage.push(s);
        self
    }

    /// Declare programs the command runs itself. See [`Invocation::needs`].
    pub fn needs<I, P>(mut self, programs: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.needs.extend(programs.into_iter().map(Into::into));
        self
    }

    /// The directories settings give the invocation's tools, which go in
    /// front of `PATH` for it alone.
    pub fn tool_dirs(&self) -> Vec<PathBuf> {
        crate::tools::tool_dirs(self.tools.iter().map(|t| t.0.name()))
    }

    pub fn ports(&self) -> impl Iterator<Item = &str> {
        self.args
            .iter()
            .chain(self.env.iter().map(|(_, v)| v))
            .filter_map(|a| match a {
                Arg::Port(n) => Some(n.as_str()),
                Arg::Lit(_) | Arg::Threads(_) => None,
            })
    }
}

impl fmt::Display for Invocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (k, v) in &self.env {
            write!(f, "{k}={v} ")?;
        }
        write!(f, "{}", shell_quote(self.program.as_os_str()))?;
        for a in &self.args {
            write!(f, " {a}")?;
        }
        Ok(())
    }
}

/// How a service is stopped once the step's command has finished.
#[derive(Clone, Copy, Debug)]
pub enum StopRule {
    /// Send SIGTERM to its process group straight away. Having to follow
    /// that with SIGKILL is a step error.
    Terminate,
    /// Its outputs are only complete after a clean exit, so wait this long
    /// for it to exit by itself. Having to stop it is a step error. No flow
    /// uses this yet.
    #[allow(dead_code)]
    Wait(Duration),
}

/// How long a service is given to exit after SIGTERM before it is killed,
/// unless it says otherwise.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// What shows that a service is ready for the step's command to start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ready {
    /// Its port is in the LISTEN state.
    Port,
    /// A file it writes is there. No flow uses this yet.
    #[allow(dead_code)]
    File(PathBuf),
    /// A line of its log matches this regular expression. No flow uses
    /// this yet.
    #[allow(dead_code)]
    Log(String),
}

/// A program started before the step's command and stopped after it.
#[derive(Clone, Debug)]
pub struct Service {
    pub name: String,
    pub invocation: Invocation,
    /// The named ports the service is given, each allocated when the step
    /// starts. The first is the one it listens on to show it is ready.
    pub ports: Vec<String>,
    /// How it shows it is ready.
    pub ready: Ready,
    pub ready_timeout: Duration,
    pub stop: StopRule,
    /// How long it is given to exit after SIGTERM before it is killed.
    pub stop_timeout: Duration,
    /// Files from the repo it reads, keyed like a step's inputs, by
    /// `SERVICE.NAME`.
    pub inputs: Vec<Input>,
    /// What it writes that is kept, such as a log, a coverage database or
    /// waves. Each must exist once the service has stopped, and is an
    /// output of the step named `SERVICE.NAME`, which other steps read and
    /// the cache stores.
    pub outputs: Vec<Output>,
}

impl Service {
    /// A service that is ready when it listens on its port, and is stopped
    /// with SIGTERM as soon as the command ends.
    pub fn new(name: &str, port: &str, invocation: Invocation) -> Service {
        Service {
            name: name.to_owned(),
            invocation,
            ports: vec![port.to_owned()],
            ready: Ready::Port,
            ready_timeout: Duration::from_secs(60),
            stop: StopRule::Terminate,
            stop_timeout: STOP_TIMEOUT,
            inputs: Vec::new(),
            outputs: Vec::new(),
        }
    }

    /// Give the service another named port, such as a debug port.
    /// No flow uses this yet.
    #[allow(dead_code)]
    pub fn port(mut self, name: &str) -> Service {
        self.ports.push(name.to_owned());
        self
    }

    /// The port it listens on to show it is ready.
    pub fn main_port(&self) -> &str {
        &self.ports[0]
    }

    /// Declare a file from the repo the service reads.
    /// No flow uses this yet.
    #[allow(dead_code)]
    pub fn input(mut self, name: &str, path: impl Into<PathBuf>) -> Service {
        self.inputs.push(Input {
            name: name.to_owned(),
            path: path.into(),
        });
        self
    }

    /// Declare a file the service writes that is kept.
    pub fn output(mut self, name: &str, path: impl Into<PathBuf>) -> Service {
        self.outputs.push(Output {
            name: name.to_owned(),
            path: path.into(),
            debug: false,
        });
        self
    }

    /// The service's log, where its stdout and stderr go.
    pub fn log(&self, step_dir: &Path) -> PathBuf {
        step_dir.join(format!("{}.log", self.name))
    }
}

#[derive(Clone, Debug)]
pub enum ExitCodes {
    Only(Vec<i32>),
    Any,
}

impl ExitCodes {
    pub fn contains(&self, code: i32) -> bool {
        match self {
            ExitCodes::Only(codes) => codes.contains(&code),
            ExitCodes::Any => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed(String),
    StepError(String),
    SetupError(String),
    Skipped,
}

impl Outcome {
    pub fn label(&self) -> &'static str {
        match self {
            Outcome::Passed => "passed",
            Outcome::Failed(_) => "failed",
            Outcome::StepError(_) => "step error",
            Outcome::SetupError(_) => "setup error",
            Outcome::Skipped => "skipped",
        }
    }

    pub fn message(&self) -> Option<&str> {
        match self {
            Outcome::Failed(m) | Outcome::StepError(m) | Outcome::SetupError(m) => Some(m),
            Outcome::Passed | Outcome::Skipped => None,
        }
    }

    /// Order used to combine outcomes: the worst one wins.
    pub fn severity(&self) -> u8 {
        match self {
            Outcome::Passed => 0,
            Outcome::Skipped => 1,
            Outcome::Failed(_) => 2,
            Outcome::StepError(_) => 3,
            Outcome::SetupError(_) => 4,
        }
    }
}

/// What a judge is given: how the step's command ended, its directory, and
/// its parsed results, if it has a parse function.
pub struct Judging<'a> {
    pub code: i32,
    pub dir: &'a Path,
    pub parsed: Option<&'a serde_json::Value>,
}

/// Decides passed or failed for a step that completed. A function can't be
/// hashed: a plugin's judge is keyed by the plugin's hash in the step's
/// `params`, and doris's own part in one by [`crate::cache::KEY_PROTOCOL`].
pub type Judge = Arc<dyn Fn(&Judging) -> Outcome + Send + Sync>;

/// A judge made from a function of the exit code and the step's directory.
#[cfg(all(test, unix))]
pub fn judge_by(f: fn(i32, &Path) -> Outcome) -> Judge {
    Arc::new(move |j: &Judging| f(j.code, j.dir))
}

/// Reads what a step wrote, once it completed, into results that its judge
/// and its flow read, such as a linter's messages from its logs. Run
/// in-process, in the step's directory.
pub type ParseFn = Arc<dyn Fn(&Path) -> Result<serde_json::Value> + Send + Sync>;

/// What a running step has done so far, read from its directory: the tests
/// a tool has got through, as its log says. `None` if there is nothing to
/// say yet. It is called about once a second while the step runs, so it
/// must be quick, and it must cope with a file that is half written.
pub type ProgressFn = Arc<dyn Fn(&Path) -> Option<Progress> + Send + Sync>;

/// How far a running step has got.
#[derive(Clone, Debug, PartialEq)]
pub struct Progress {
    /// In a few words, shown beside the step's job.
    pub text: String,
    /// The share of its work done, from 0 to 1, if the step knows how much
    /// there is. It moves the step's bar in the status table.
    pub done: Option<f64>,
}

/// A step's parse function, and the output it writes the results to.
#[derive(Clone)]
pub struct Parse {
    /// The output that holds the results, as JSON.
    pub output: String,
    pub parse: ParseFn,
}

/// The name a pattern or a readiness check gives the command's standard
/// output, which is kept in the step's directory.
pub const STDOUT: &str = "stdout";
/// The same for its standard error.
pub const STDERR: &str = "stderr";

/// A regular expression looked for in one of a step's outputs, by the
/// output's name, or in `stdout` or `stderr`. It is matched line by line:
/// `^` and `$` are the ends of a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    pub regex: String,
    pub output: String,
}

impl Pattern {
    /// `text` as it is, anywhere in `output`.
    pub fn text(output: &str, text: &str) -> Pattern {
        Pattern {
            regex: regex::escape(text),
            output: output.to_owned(),
        }
    }

    /// The regular expression `regex` in `output`.
    pub fn regex(output: &str, regex: &str) -> Pattern {
        Pattern {
            regex: regex.to_owned(),
            output: output.to_owned(),
        }
    }

    pub fn compile(&self) -> Result<regex::Regex> {
        regex::RegexBuilder::new(&self.regex)
            .multi_line(true)
            .build()
            .map_err(|e| anyhow!("pattern `{}`: {e}", self.regex))
    }
}

/// A condition checked before any step of a run starts, so that a run that
/// can't succeed fails in seconds, not after its upstream work. A program an
/// invocation runs by name is checked without being declared.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Precheck {
    /// A program on `PATH`.
    Program(PathBuf),
    /// A tool at this version or a later one, as its probe reports it. The
    /// first run of digits and dots in each is compared, number by number.
    /// No flow uses this yet.
    #[allow(dead_code)]
    Version { tool: String, at_least: String },
    /// An environment variable set to something.
    Env(String),
    /// A file or directory that exists.
    File(PathBuf),
    /// A command that exits with code 0. No flow uses this yet.
    #[allow(dead_code)]
    Command(Vec<String>),
    /// A cgroup doris can make a cgroup per step in, for
    /// `resources.enforce = cgroup`: this one, or doris's own.
    Cgroup(Option<PathBuf>),
}

impl fmt::Display for Precheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Precheck::Program(p) => write!(f, "program `{}` on PATH", p.display()),
            Precheck::Version { tool, at_least } => write!(f, "`{tool}` {at_least} or later"),
            Precheck::Env(var) => write!(f, "environment variable `{var}` set"),
            Precheck::File(path) => write!(f, "`{}` exists", path.display()),
            Precheck::Command(command) => write!(f, "`{}` exits with code 0", command.join(" ")),
            Precheck::Cgroup(Some(dir)) => write!(f, "cgroup `{}` delegated", dir.display()),
            Precheck::Cgroup(None) => write!(f, "doris's own cgroup delegated"),
        }
    }
}

/// An output of a step, as another step refers to it. Reading one is what
/// makes a step depend on the step that wrote it.
#[derive(Clone, Debug)]
pub struct Artefact {
    pub step: String,
    pub name: String,
    pub path: PathBuf,
}

pub type InProcessFn = Box<dyn Fn(&Path) -> Result<()> + Send + Sync>;

// A job has a handful of steps, so the size of one is of no account.
#[allow(clippy::large_enum_variant)]
pub enum Action {
    Exec(Invocation),
    /// An in-process function, given the step's directory.
    InProcess(InProcessFn),
    /// Child steps: the step is a cache unit. It is cached as a whole, by
    /// its own inputs, and only the outputs it exports are stored. What
    /// else its children write is scratch.
    Unit(Vec<Step>),
    /// Child steps: the step is a composite step. It has no command of its
    /// own, and each of its children is a step like any other, cached by
    /// itself. A job's composite steps are flattened when it is planned
    /// (see `exec::flatten`): a child is named `PARENT/CHILD`, runs after
    /// what its parent runs after, and an artefact the parent exports is
    /// read from the child that writes it.
    Group(Vec<Step>),
}

/// A file or directory the step produces. It must exist when the step
/// completes, and is what the cache stores.
#[derive(Clone, Debug)]
pub struct Output {
    pub name: String,
    pub path: PathBuf,
    /// Only of use for looking into the step, such as a raw log. A debug
    /// output is kept and cached only in a run with `--debug`.
    pub debug: bool,
}

/// A file or directory from the repo that the step reads. Its content is
/// part of the cache key. For a directory, that is the files git would track.
#[derive(Clone, Debug)]
pub struct Input {
    pub name: String,
    pub path: PathBuf,
}

pub struct Step {
    pub name: String,
    /// The step's own working directory. It is emptied before the step runs.
    pub dir: PathBuf,
    pub action: Action,
    /// Steps that must pass first. Their outputs are part of the cache key.
    /// Reading another step's artefact adds the step here, so a flow names
    /// a dependency once.
    pub deps: Vec<String>,
    /// The artefacts of other steps that it reads.
    pub reads: Vec<Artefact>,
    /// What an in-process function was made from, such as an option it
    /// captured. A function can't be hashed, so what changes its result is
    /// said here, and is part of the cache key.
    pub params: Vec<String>,
    pub inputs: Vec<Input>,
    /// Conditions checked before any step of the run starts, on top of
    /// those its invocations declare.
    pub prechecks: Vec<Precheck>,
    pub services: Vec<Service>,
    pub outputs: Vec<Output>,
    pub timeout: Option<Duration>,
    pub complete_on: ExitCodes,
    /// Each must match in its output, or the tool did not finish normally:
    /// a step error.
    pub pass_patterns: Vec<Pattern>,
    /// A match of any in its output fails the step.
    pub fail_patterns: Vec<Pattern>,
    /// A step that completed with an exit code other than 0 fails, with
    /// this message: `{code}` in it is the code. It is data, so unlike a
    /// judge it is part of the cache key, for a tool whose exit code is
    /// its verdict.
    pub fail_on_exit: Option<String>,
    pub judge: Option<Judge>,
    /// What reads the step's results from what it wrote, once it completed:
    /// its judge is given them, and the flow reads them from the output.
    pub parse: Option<Parse>,
    /// What the step has done so far, read from what it has written while
    /// it runs, to show beside it in the run's status. Only shown, so not
    /// keyed.
    pub progress: Option<ProgressFn>,
    /// Run even if a step it depends on failed, as a report of failures
    /// does. It is still skipped after a step that did not complete.
    pub run_after_fail: bool,
    /// The result can't be repeated, so it must never be cached.
    pub volatile: bool,
    /// What the step holds from the resource pools on top of what its
    /// invocations declare, such as memory. A flow's config sets it, since
    /// how much a step needs depends on the design.
    pub holds: BTreeMap<String, u64>,
    /// A child of a cache unit that works in the unit's own directory,
    /// beside its siblings. It is not emptied before it runs, and its
    /// command's logs are named after it. `Step::unit` sets it.
    pub shares_dir: bool,
}

impl Step {
    fn new(name: &str, dir: PathBuf, action: Action) -> Self {
        Step {
            name: name.to_owned(),
            dir,
            action,
            deps: Vec::new(),
            reads: Vec::new(),
            params: Vec::new(),
            inputs: Vec::new(),
            prechecks: Vec::new(),
            services: Vec::new(),
            outputs: Vec::new(),
            timeout: None,
            complete_on: ExitCodes::Only(vec![0]),
            pass_patterns: Vec::new(),
            fail_patterns: Vec::new(),
            fail_on_exit: None,
            judge: None,
            parse: None,
            progress: None,
            run_after_fail: false,
            volatile: false,
            holds: BTreeMap::new(),
            shares_dir: false,
        }
    }

    pub fn exec(name: &str, dir: PathBuf, inv: Invocation) -> Self {
        Step::new(name, dir, Action::Exec(inv))
    }

    /// A step that runs `f`. Outside tests, an in-process step is a plugin's
    /// callback, or the FPGA flow's snapshot, made with [`Step::with_action`].
    #[cfg(test)]
    pub fn in_process(name: &str, dir: PathBuf, f: InProcessFn) -> Self {
        Step::new(name, dir, Action::InProcess(f))
    }

    /// A cache unit: a step with child steps and no command of its own.
    /// The children's directories are in `dir`, and each runs once those it
    /// depends on are done, beside any others that fit in what the unit
    /// holds. A child only completes or not: the unit has the verdict, from
    /// what it exports. No flow has one yet.
    #[allow(dead_code)]
    pub fn unit(name: &str, dir: PathBuf, mut children: Vec<Step>) -> Self {
        for child in &mut children {
            child.shares_dir = child.dir == dir;
        }
        Step::new(name, dir, Action::Unit(children))
    }

    /// A composite step: child steps grouped under one name, each cached
    /// by itself. The children's directories are in `dir`. No flow has one
    /// yet.
    #[allow(dead_code)]
    pub fn group(name: &str, dir: PathBuf, children: Vec<Step>) -> Self {
        Step::new(name, dir, Action::Group(children))
    }

    /// Export a child's artefact from a cache unit or a composite step: an
    /// output of the parent, named `CHILD.OUTPUT`, which other steps read.
    /// A unit's exports are what the cache stores of it.
    #[allow(dead_code)]
    pub fn export(self, artefact: &Artefact) -> Self {
        let name = format!("{}.{}", artefact.step, artefact.name);
        self.output(&name, &artefact.path)
    }

    /// A step that does `action`, for a tool that gives either kind.
    pub fn with_action(name: &str, dir: PathBuf, action: Action) -> Self {
        Step::new(name, dir, action)
    }

    /// Run after `dep` without reading anything of it. A step that reads
    /// an artefact says so with [`Step::reads`], and no flow needs this.
    #[allow(dead_code)]
    pub fn after(mut self, dep: &str) -> Self {
        self.deps.push(dep.to_owned());
        self
    }

    /// Parse what the step wrote, once it completed, into `path`, the
    /// output `name`. Its judge is given the results.
    pub fn parsed(mut self, name: &str, path: impl Into<PathBuf>, parse: ParseFn) -> Self {
        self = self.output(name, path);
        self.parse = Some(Parse {
            output: name.to_owned(),
            parse,
        });
        self
    }

    /// Show what `progress` reads from the step's directory beside the step
    /// while it runs. See [`ProgressFn`].
    pub fn progress(mut self, progress: ProgressFn) -> Self {
        self.progress = Some(progress);
        self
    }

    pub fn input(mut self, name: &str, path: impl Into<PathBuf>) -> Self {
        self.inputs.push(Input {
            name: name.to_owned(),
            path: path.into(),
        });
        self
    }

    pub fn output(mut self, name: &str, path: impl Into<PathBuf>) -> Self {
        self.outputs.push(Output {
            name: name.to_owned(),
            path: path.into(),
            debug: false,
        });
        self
    }

    /// Declare an output that is only kept and cached in a run with
    /// `--debug`. See [`Output::debug`].
    pub fn debug_output(mut self, name: &str, path: impl Into<PathBuf>) -> Self {
        self.outputs.push(Output {
            name: name.to_owned(),
            path: path.into(),
            debug: true,
        });
        self
    }

    /// The step's output `name`, for another step to read. Panics if the
    /// step declares no such output: a flow names its own steps' outputs.
    pub fn artefact(&self, name: &str) -> Artefact {
        let out = self
            .outputs
            .iter()
            .find(|o| o.name == name)
            .unwrap_or_else(|| panic!("step `{}` declares no output `{name}`", self.name));
        Artefact {
            step: self.name.clone(),
            name: name.to_owned(),
            path: out.path.clone(),
        }
    }

    /// Read an artefact of another step, which this step then runs after.
    pub fn reads(mut self, artefact: &Artefact) -> Self {
        if !self.deps.contains(&artefact.step) {
            self.deps.push(artefact.step.clone());
        }
        self.reads.push(artefact.clone());
        self
    }

    pub fn precheck(mut self, check: Precheck) -> Self {
        self.prechecks.push(check);
        self
    }

    /// Key the step on something its in-process function captured. See
    /// [`Step::params`].
    pub fn param(mut self, what: &str, value: impl fmt::Debug) -> Self {
        self.params.push(format!("{what}={value:?}"));
        self
    }

    /// The file a pattern's `output` names: a declared output, or the
    /// command's `stdout` or `stderr`.
    pub fn pattern_source(&self, output: &str) -> Option<PathBuf> {
        match output {
            STDOUT => Some(self.stdout()),
            STDERR => Some(self.stderr()),
            name => self
                .outputs
                .iter()
                .find(|o| o.name == name)
                .map(|o| o.path.clone())
                // `SERVICE.log` is a service's log, declared or not.
                .or_else(|| {
                    self.services
                        .iter()
                        .find(|s| name == format!("{}.log", s.name))
                        .map(|s| s.log(&self.dir))
                }),
        }
    }

    /// Add a service. Its inputs and outputs become the step's, named
    /// `SERVICE.NAME`: they are keyed, checked and cached as the step's are,
    /// and an output is checked once the service has stopped, with the
    /// step's own.
    pub fn service(mut self, s: Service) -> Self {
        for i in &s.inputs {
            self = self.input(&format!("{}.{}", s.name, i.name), i.path.clone());
        }
        for o in &s.outputs {
            self.outputs.push(Output {
                name: format!("{}.{}", s.name, o.name),
                path: o.path.clone(),
                debug: o.debug,
            });
        }
        self.services.push(s);
        self
    }

    /// Hold `amount` of the resource pool `pool` while the step runs, on
    /// top of what its invocations declare, such as memory a flow knows the
    /// step needs. A flow's config can still change it.
    /// No flow uses this yet: their memory and disk come from config.
    #[allow(dead_code)]
    pub fn hold(mut self, pool: &str, amount: u64) -> Self {
        self.holds.insert(pool.to_owned(), amount);
        self
    }

    /// Where the command's standard output goes: `stdout.log` in the
    /// step's directory, or `CHILD.stdout.log` for a child that shares its
    /// unit's.
    pub fn stdout(&self) -> PathBuf {
        self.log("stdout.log")
    }

    pub fn stderr(&self) -> PathBuf {
        self.log("stderr.log")
    }

    fn log(&self, name: &str) -> PathBuf {
        match self.shares_dir {
            true => self.dir.join(format!("{}.{name}", self.name)),
            false => self.dir.join(name),
        }
    }

    /// The steps that run a command or a function: the step itself, or the
    /// leaves under a cache unit or a composite step.
    pub fn leaves(&self) -> Vec<&Step> {
        match &self.action {
            Action::Unit(children) | Action::Group(children) => {
                children.iter().flat_map(Step::leaves).collect()
            }
            _ => vec![self],
        }
    }

    /// The parts of a step that runs a command, as resources are given
    /// and measured: its command, then each service, by name. None for
    /// a step that runs no command of its own.
    pub fn parts(&self) -> Vec<(Option<&str>, &Invocation)> {
        let Action::Exec(cmd) = &self.action else {
            return Vec::new();
        };
        std::iter::once((None, cmd))
            .chain(
                self.services
                    .iter()
                    .map(|s| (Some(s.name.as_str()), &s.invocation)),
            )
            .collect()
    }

    /// Every invocation the step itself runs: its command, then its
    /// services. A cache unit runs none: its children do.
    pub fn invocations(&self) -> impl Iterator<Item = &Invocation> {
        let cmd = match &self.action {
            Action::Exec(inv) => Some(inv),
            Action::InProcess(_) | Action::Unit(_) | Action::Group(_) => None,
        };
        cmd.into_iter()
            .chain(self.services.iter().map(|s| &s.invocation))
    }

    /// What the step holds from each resource pool while it runs: the sum
    /// over its command and services, which all run at once, and what the
    /// step itself declares. `all_threads` is as many threads as a step can
    /// have. A step that runs in-process holds one thread.
    pub fn resources(&self, all_threads: u64) -> BTreeMap<String, u64> {
        // A cache unit runs children that don't depend on each other side
        // by side. It holds enough of each pool for its widest set of such
        // children, the children at one depth, and they share it.
        if let Action::Unit(children) = &self.action {
            let mut all = self.holds.clone();
            for level in levels(children) {
                let mut sum: BTreeMap<String, u64> = BTreeMap::new();
                for child in level {
                    for (pool, count) in child.resources(all_threads) {
                        *sum.entry(pool).or_insert(0) += count;
                    }
                }
                for (pool, count) in sum {
                    let held = all.entry(pool).or_insert(0);
                    *held = (*held).max(count);
                }
            }
            if let Some(threads) = all.get_mut(THREADS) {
                // No more than a step can have, but at least what the
                // hungriest child needs, so that each can run.
                let most = children
                    .iter()
                    .map(|c| c.resources(all_threads).get(THREADS).copied().unwrap_or(1))
                    .max()
                    .unwrap_or(1);
                *threads = (*threads).min(all_threads.max(most)).max(1);
            }
            return all;
        }
        let mut all = self.holds.clone();
        for (pool, count) in self.invocations().flat_map(|inv| &inv.resources) {
            *all.entry(pool.clone()).or_insert(0) += count;
        }
        let threads: u64 = self.invocations().map(|inv| inv.granted(all_threads)).sum();
        // An invocation that takes every thread leaves none for the rest.
        *all.entry(THREADS.to_owned()).or_insert(0) += threads.clamp(1, all_threads.max(1));
        all
    }
}

/// Sibling steps grouped by depth: those that depend on no sibling first,
/// then those that depend only on the first, and so on. Steps at one depth
/// don't depend on each other, so they can run at once.
pub fn levels(steps: &[Step]) -> Vec<Vec<&Step>> {
    let names: std::collections::BTreeSet<&str> = steps.iter().map(|s| s.name.as_str()).collect();
    let mut depth: BTreeMap<&str, usize> = BTreeMap::new();
    // The longest path from a step that depends on no sibling. A cycle,
    // which validation rejects, stops after as many rounds as steps.
    for _ in 0..=steps.len() {
        let mut changed = false;
        for s in steps {
            let d = s
                .deps
                .iter()
                .filter(|d| names.contains(d.as_str()))
                .map(|d| depth.get(d.as_str()).map_or(1, |x| x + 1))
                .max()
                .unwrap_or(0);
            if depth.insert(&s.name, d) != Some(d) {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let count = depth.values().copied().max().map_or(0, |d| d + 1);
    let mut out: Vec<Vec<&Step>> = vec![Vec::new(); count];
    for s in steps {
        out[depth[s.name.as_str()]].push(s);
    }
    out
}
