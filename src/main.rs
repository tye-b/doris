// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

mod cache;
mod clean;
mod compat;
mod config;
mod cores;
mod enforce;
mod exec;
mod flows;
mod gc;
mod group;
mod lock;
mod measurements;
mod metrics;
mod plugin;
mod repo;
mod report;
mod select;
mod serve;
mod settings;
// Nothing takes a snapshot yet; until a flow does, only the tests use it.
#[cfg_attr(not(test), expect(dead_code))]
mod snapshot;
mod status;
mod step;
mod sys;
mod tools;
mod tops;
mod tree;
mod ui;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};

use crate::cache::Cache;
use crate::cores::{Core, Cores, Resolved};
use crate::exec::CacheStatus;
use crate::flows::crossing;
use crate::flows::testrig::{self, Mode};
use crate::flows::{Job, fpga, lint};
use crate::repo::{Design, Diagnostics, Repo};
use crate::step::{Action, Outcome, Step};
use crate::tools::Crossing;
use crate::tops::Contexts;
use crate::ui::{Style, Ui};

#[derive(Parser)]
#[command(name = "doris", version, about = "Infrastructure Runner")]
struct Cli {
    /// Run as if doris was started in DIR.
    #[arg(short = 'C', global = true, value_name = "DIR")]
    dir: Option<PathBuf>,
    /// Load the project file FILE, relative to the start directory, instead
    /// of the one nearest above it.
    #[arg(long, global = true, value_name = "FILE", conflicts_with = "compat")]
    project: Option<PathBuf>,
    /// Load a project made from another tool's config files, for a repo
    /// with no doris config: `dvsim` for OpenTitan's dvsim lint configs.
    /// The project is written to `scratch/doris-compat/` and loaded as
    /// with `--project`.
    #[arg(long, global = true, value_name = "FORMAT")]
    compat: Option<compat::Format>,
    /// Read settings from FILE too, after the system, user and checkout
    /// settings files and before `-j` and `--set`.
    #[arg(long = "settings", global = true, value_name = "FILE")]
    settings: Option<PathBuf>,
    /// Change a setting for this command, after every settings file: the
    /// size of a resource pool, such as `pools.xcelium=2`; `jobs.max=N`; a
    /// gc.* setting, such as `gc.auto=age+size`; `dirs.keep_failed=false`
    /// or `dirs.work_max_age=7d`; `resources.enforce=systemd` or `cgroup`;
    /// `resources.cgroup=DIR`; `resources.pin=true`; `resources.measure`;
    /// `resources.min_samples=N` or `resources.min_change=PCT`;
    /// `measurements.dir=DIR` or `off`; `measurements.max_age=AGE`;
    /// `tools.NAME.path=DIR` for a tool that is not on PATH; or
    /// `plugins.path=DIR[:DIR...]` for tool plugins beside the built-in
    /// ones. `doris settings` lists them.
    #[arg(long = "set", global = true, value_name = "KEY=VALUE")]
    set: Vec<String>,
    /// Treat a warning about the project's files as an error: a config
    /// pattern that matches no file, a core file that does not parse, or a
    /// design whose core is not under the cores roots. The command then
    /// does nothing, and exits as it would for an error in a config file.
    #[arg(long, global = true)]
    strict: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List designs and the flows each one configures.
    Flows(FlowsArgs),
    /// Check that every config file loads and matches its schema.
    Validate,
    /// Check the environment has the tools a run needs, without running.
    /// With no flow, checks every flow any design configures.
    Check(CheckArgs),
    /// Show the jobs a run would execute and which steps would run, without
    /// running anything.
    Plan(PlanArgs),
    /// Run a flow.
    Run(RunArgs),
    /// Collect cache garbage: drop the GC roots of old runs, then delete
    /// every cache entry no remaining root reaches.
    Gc(GcArgs),
    /// Make a flow's HTML reports again from its result files, or with
    /// `view`, serve the reports and open one in the browser.
    Report(ReportArgs),
    /// Remove the working directories that were kept whole: those of steps
    /// that failed or did not complete, and of debug runs. With none of
    /// `--failed`, `--interrupted` and `--debug`, all three kinds.
    Clean(CleanArgs),
    /// List every setting, its value, and the settings file or flag it
    /// came from.
    Settings,
    /// Say what each step of a flow should hold from the resource pools,
    /// from the measurements of the runs that ran it.
    Resources(ResourcesArgs),
    /// Manage the measurement store: what each step used in each run.
    Measurements {
        #[command(subcommand)]
        cmd: MeasurementsCmd,
    },
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
struct ReportArgs {
    #[command(subcommand)]
    cmd: Option<ReportCmd>,
    /// The flow whose reports to write, from the result files in the
    /// scratch directory.
    flow: Option<Flow>,
    /// Designs to write the report of. All designs with a result if none
    /// are given.
    designs: Vec<String>,
}

#[derive(Subcommand)]
enum ReportCmd {
    /// Serve the reports on this machine and open one in the browser. Every
    /// page is made when it is asked for, so it has this doris's layout.
    View {
        /// The run to open: a GC root's ID, a unique prefix of it, a pin
        /// name, or `latest`. The list of results and runs if not given.
        run: Option<String>,
        /// The port to listen on, on 127.0.0.1. Any free port by default.
        #[arg(long, value_name = "PORT", default_value_t = 0)]
        port: u16,
        /// Don't open a browser; only print the address.
        #[arg(long)]
        no_open: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Flow {
    Testrig,
    Lint,
    Cdc,
    Rdc,
    Fpga,
}

impl Flow {
    /// Every flow, in the order `doris flows` lists them.
    const ALL: [Flow; 5] = [Flow::Testrig, Flow::Lint, Flow::Cdc, Flow::Rdc, Flow::Fpga];

    /// The name the command line uses.
    fn name(self) -> &'static str {
        match self {
            Flow::Testrig => "testrig",
            Flow::Lint => "lint",
            Flow::Cdc => "cdc",
            Flow::Rdc => "rdc",
            Flow::Fpga => fpga::NAME,
        }
    }

    /// The crossing check the flow is, if it is CDC or RDC.
    fn crossing(self) -> Option<Crossing> {
        match self {
            Flow::Cdc => Some(Crossing::Cdc),
            Flow::Rdc => Some(Crossing::Rdc),
            Flow::Testrig | Flow::Lint | Flow::Fpga => None,
        }
    }

    /// The flow `name` names, if any.
    fn named(name: &str) -> Option<Flow> {
        Flow::ALL.into_iter().find(|f| f.name() == name)
    }
}

/// Which jobs a command covers: the flow, designs and job IDs, and filters
/// on the jobs' attributes (see `select`).
#[derive(clap::Args, Clone, Default)]
struct Choose {
    /// The flow, then designs, job IDs and named filter sets. The flow can
    /// be left out: a job ID names its own, and otherwise every flow is
    /// chosen from. A design is its name, or a glob on design names, such
    /// as `'earlgrey/*'`. A job is its ID, such as `lint/aes@verilator`, or
    /// a glob on job IDs. `@NAME` adds the project file's filter set NAME.
    /// With none, every job of the chosen flows.
    #[arg(value_name = "[FLOW] [DESIGN|JOB|@SET]")]
    args: Vec<String>,
    /// Only the jobs in this top's context: the top, its own designs, and
    /// the shared designs it uses, there. `-i top=TOP`. Can be given more
    /// than once.
    #[arg(long, value_name = "TOP")]
    top: Vec<String>,
    /// Only the jobs that use this tool in one of the flow's roles, such as
    /// `verilator`. `-i tool=TOOL`. Can be given more than once.
    #[arg(long, value_name = "TOOL")]
    tool: Vec<String>,
    /// Only the jobs of shared designs. `-i scope=shared`.
    #[arg(long)]
    shared: bool,
    /// Keep only the jobs with an attribute that matches: `flow`, `design`,
    /// `top`, `scope`, `tool`, `tool.ROLE` or `tag`, such as `tag=slow`.
    /// Filters of one key are ORed, and of different keys ANDed. Can be
    /// given more than once.
    #[arg(short = 'i', long = "include", value_name = "KEY=GLOB")]
    include: Vec<select::Filter>,
    /// Leave out the jobs with an attribute that matches. Can be given more
    /// than once, and wins over every include.
    #[arg(short = 'x', long = "exclude", value_name = "KEY=GLOB")]
    exclude: Vec<select::Filter>,
}

impl Choose {
    /// The jobs of `flow`, or of these designs in it.
    fn of(flow: Flow, designs: &[String]) -> Choose {
        let mut args = vec![flow.name().to_owned()];
        args.extend(designs.iter().cloned());
        Choose {
            args,
            ..Choose::default()
        }
    }

    /// Whether anything narrows the choice below every job of the flow.
    fn narrows(&self) -> bool {
        self.args.len() > 1
            || self.args.first().is_some_and(|a| Flow::named(a).is_none())
            || !(self.top.is_empty()
                && self.tool.is_empty()
                && !self.shared
                && self.include.is_empty()
                && self.exclude.is_empty())
    }
}

/// Which jobs, and which of their steps, a command covers.
#[derive(clap::Args, Clone, Default)]
struct Selection {
    #[command(flatten)]
    choose: Choose,
    /// Only the jobs of the last run in this checkout that did not pass,
    /// of the flow if one is given.
    #[arg(long)]
    failed: bool,
    /// Only the jobs whose IDs this file lists, one per line, as `doris
    /// plan --ids` prints them. Blank lines and lines starting with `#`
    /// are skipped.
    #[arg(long, value_name = "FILE")]
    jobs_from: Option<PathBuf>,
    /// Stop each job after this step.
    #[arg(long, value_name = "STEP")]
    until: Option<String>,
    /// TestRIG: rerun saved traces instead of generating new tests.
    #[arg(long)]
    replay: bool,
    /// TestRIG: generate N tests per test group, instead of the config
    /// file's `tests.count`.
    #[arg(long, value_name = "N", conflicts_with = "replay",
          value_parser = clap::value_parser!(u32).range(1..))]
    tests: Option<u32>,
    /// TestRIG: generate the tests from this seed, instead of the config
    /// file's `tests.seed`. `random` picks a new one. A run with a seed it
    /// has had before is taken from the cache.
    #[arg(long, value_name = "N|random", conflicts_with = "replay")]
    seed: Option<testrig::Seed>,
}

impl Selection {
    /// Every job of `flow`, or of these designs in it.
    fn of(flow: Flow, designs: &[String]) -> Selection {
        Selection {
            choose: Choose::of(flow, designs),
            ..Selection::default()
        }
    }
}

#[derive(clap::Args)]
struct PlanArgs {
    #[command(flatten)]
    sel: Selection,
    /// Show every step in full: its directory, cache key, the steps it runs
    /// after, inputs, exact command, services and outputs.
    #[arg(short, long)]
    verbose: bool,
    /// Print only the chosen jobs' IDs, one per line, as `--jobs-from`
    /// reads them.
    #[arg(long, conflicts_with = "verbose")]
    ids: bool,
    /// Also list every job left out, and why: the filter that left it out,
    /// or that no design or job named matches it.
    #[arg(long)]
    explain: bool,
}

#[derive(clap::Args)]
struct FlowsArgs {
    /// Show each design as a tree of the flows it configures, instead of a
    /// table with a column per flow.
    /// Designs nest under the designs whose FuseSoC cores depend on them.
    #[arg(short, long)]
    tree: bool,
    /// With `--tree`, show every FuseSoC core, not only designs. A core
    /// already shown is marked `(*)` and not expanded again.
    #[arg(short, long, requires = "tree")]
    all_cores: bool,
    /// Show the design file, and each flow's config file relative to the
    /// design file's directory. With `--all-cores`, each core's file too.
    #[arg(short, long)]
    verbose: bool,
}

#[derive(clap::Args)]
struct CheckArgs {
    /// The flow to check. Every flow any design configures if none is given.
    flow: Option<Flow>,
    /// Designs to check. All designs with the flow configured if none are
    /// given.
    #[arg(requires = "flow")]
    designs: Vec<String>,
    /// Stop each job after this step.
    #[arg(long, value_name = "STEP", requires = "flow")]
    until: Option<String>,
    /// TestRIG: rerun saved traces instead of generating new tests.
    #[arg(long, requires = "flow")]
    replay: bool,
}

impl CheckArgs {
    /// The run being checked, or `None` to check every configured flow.
    fn selection(self) -> Option<Selection> {
        let mut sel = Selection::of(self.flow?, &self.designs);
        sel.until = self.until;
        sel.replay = self.replay;
        Some(sel)
    }
}

#[derive(clap::Args)]
struct RunArgs {
    #[command(flatten)]
    sel: Selection,
    /// Maximum number of steps run at once, over every job.
    #[arg(short = 'j', long, value_name = "N")]
    jobs: Option<usize>,
    /// Run steps even if they are cached, and replace the cached results:
    /// every selected step, or with `--rerun=STEP,...` only the steps of
    /// those names. Steps downstream of them run again only if their
    /// outputs change.
    #[arg(long, value_name = "STEP,...", num_args = 0..=1, require_equals = true,
          value_delimiter = ',')]
    rerun: Option<Vec<String>>,
    /// Take steps from the cache as usual, but store nothing in it.
    #[arg(long)]
    no_store: bool,
    /// Neither take steps from the cache nor store them in it: every
    /// step runs.
    #[arg(long, conflicts_with_all = ["rerun", "no_store", "debug"])]
    no_cache: bool,
    /// Keep every step's working directory whole, and its debug outputs in
    /// the cache. A step whose cache entry has no debug outputs runs again.
    #[arg(long)]
    debug: bool,
}

#[derive(clap::Args)]
struct CleanArgs {
    /// Only the working directories of these jobs, chosen as `doris run`
    /// chooses them. Every flow's, of every job, if none is given.
    #[command(flatten)]
    choose: Choose,
    /// Those of steps that failed.
    #[arg(long)]
    failed: bool,
    /// Those of steps that did not complete: a step error, a setup error
    /// or an interrupt.
    #[arg(long)]
    interrupted: bool,
    /// Those kept by a run with `--debug`.
    #[arg(long)]
    debug: bool,
    /// List them and the space they use, and remove nothing.
    #[arg(long)]
    dry_run: bool,
}

#[derive(clap::Args)]
struct ResourcesArgs {
    /// The flow whose steps to list.
    flow: Flow,
    /// Designs whose flow configs to list. Every design that configures
    /// the flow if none are given.
    designs: Vec<String>,
}

#[derive(Subcommand)]
enum MeasurementsCmd {
    /// Copy measurement files into the store, such as those a CI job
    /// uploaded. A directory is imported file by file.
    Import {
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
    },
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
struct GcArgs {
    #[command(subcommand)]
    cmd: Option<GcCmd>,
    /// Drop unpinned roots older than this, such as `7d`. Short for
    /// `--set gc.keep_age=AGE`.
    #[arg(long, value_name = "AGE")]
    older_than: Option<String>,
    /// Then drop the oldest roots until the cache is within this size,
    /// such as `100G`. Short for `--set gc.max_size=SIZE`.
    #[arg(long, value_name = "SIZE")]
    max_size: Option<String>,
    /// List the roots that would go and the space freed, and change
    /// nothing.
    #[arg(long)]
    dry_run: bool,
    /// Drop roots by age alone, even the newest root of a job or branch.
    /// Pinned roots are still kept. Short for `--set gc.keep_latest=none`.
    #[arg(short, long)]
    force: bool,
}

#[derive(Subcommand)]
enum GcCmd {
    /// List the GC roots: one per run, with what it keeps alive.
    Roots,
    /// Protect a root from collection.
    Pin {
        /// A root's ID, a prefix of it, its pin name, or `latest`.
        root: String,
        /// A name to refer to the root by, such as `release-1.2`.
        #[arg(long)]
        name: Option<String>,
    },
    /// Remove a root's protection.
    Unpin {
        /// A root's ID, a prefix of it, its pin name, or `latest`.
        root: String,
    },
}

/// doris's exit codes, by the names the book's "Exit codes" gives them. A
/// script sees only the number, so a code never changes its meaning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    /// It did what was asked, and everything passed.
    Ok = 0,
    /// It ran, and the design or the environment failed.
    Failed = 1,
    /// It could not do what was asked at all.
    CannotRun = 2,
    /// A run went wrong in a way that is not the design's.
    Error = 3,
}

impl From<Exit> for ExitCode {
    fn from(e: Exit) -> ExitCode {
        ExitCode::from(e as u8)
    }
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            Exit::CannotRun.into()
        }
    }
}

/// Errors before the repo root is known are printed by `main` as they are.
/// After that, everything printed goes through `Ui`.
fn real_main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let start = match cli.dir {
        Some(d) => d,
        None => std::env::current_dir()?,
    };
    // The project file to load, if not the one found by walking up.
    let project = match cli.compat {
        Some(format) => {
            let file = compat::project(format, &start)?;
            eprintln!(
                "note: using the doris project made from {} configs: {}",
                format.name(),
                file.display()
            );
            Some(file)
        }
        None => cli.project.clone(),
    };
    let project = project.as_deref();
    // Settings are read for every command, with the checkout's own layer
    // if there is a checkout, before anything else is done.
    let jobs = match &cli.cmd {
        Cmd::Run(args) => args.jobs,
        _ => None,
    };
    let sources = settings::sources(
        repo::find_root(&start, project).as_deref(),
        cli.settings.as_deref(),
        jobs,
        &cli.set,
    )?;
    let settings = settings::Settings::load(&sources)?;
    for w in &settings.warnings {
        eprintln!("warning: {w}");
    }
    plugin::set_dirs(settings.plugin_dirs.clone());
    settings.check_tools()?;
    tools::set_tool_paths(settings.tool_paths.clone());
    // The cache is per user, not per repo: managing it needs no project.
    let cmd = match cli.cmd {
        Cmd::Gc(args) => return gc(args, &settings),
        Cmd::Settings => return Ok(print_settings(&settings)),
        Cmd::Measurements { cmd } => return measurements_cmd(cmd, &settings),
        // The runs are in the cache too. A checkout, if there is one, only
        // adds its latest results and picks its runs out, so its configs are
        // not loaded: one that doesn't load doesn't hide the reports.
        Cmd::Report(ReportArgs {
            cmd: Some(ReportCmd::View { run, port, no_open }),
            ..
        }) => return view_reports(&start, project, run.as_deref(), port, no_open),
        cmd => cmd,
    };
    let (repo, diag) = Repo::discover(&start, project)?;
    let ui = Ui::new(&diag.root)
        .with_auto_color()
        .with_live_status()
        .with_strict(cli.strict);
    if let Cmd::Validate = cmd {
        return Ok(validate(&ui, &diag));
    }
    let warned = ui.file_warnings(&diag.warnings);
    if !diag.errors.is_empty() || warned.is_err() {
        for e in &diag.errors {
            ui.error(e);
        }
        if let Err(e) = warned {
            ui.error(&e);
        }
        return Ok(Exit::CannotRun.into());
    }
    let repo = repo.expect("a repo loads when there are no errors");
    match command(&ui, &repo, cmd, &settings) {
        Ok(code) => Ok(code),
        Err(e) => {
            ui.error(&e);
            Ok(Exit::CannotRun.into())
        }
    }
}

fn command(ui: &Ui, repo: &Repo, cmd: Cmd, settings: &settings::Settings) -> Result<ExitCode> {
    match cmd {
        Cmd::Validate | Cmd::Gc(_) | Cmd::Settings | Cmd::Measurements { .. } => {
            unreachable!("handled before the repo is used")
        }
        Cmd::Flows(args) => {
            let lines = if args.tree {
                let (cores, mut warnings) = Cores::load(&repo.cores_root);
                let tree = DesignTree::new(&repo.designs, &cores);
                for (d, core) in repo.designs.iter().zip(&tree.cores) {
                    if let (Some(name), None) = (&d.core, core) {
                        warnings.push(format!(
                            "design `{}`: no core `{name}` under the cores roots",
                            d.name
                        ));
                    }
                }
                ui.file_warnings(&warnings)?;
                tree.lines(ui, args.all_cores, args.verbose)
            } else {
                flows_table(ui, &repo.designs, args.verbose)
            };
            for line in lines {
                println!("{line}");
            }
            Ok(Exit::Ok.into())
        }
        Cmd::Check(args) => match args.selection() {
            Some(sel) => check(ui, repo, &by_flow(plan(ui, repo, &sel)?), settings),
            None => check(ui, repo, &plan_all(ui, repo)?, settings),
        },
        Cmd::Plan(args) => {
            let cache = Cache::open(&repo.root, false)?;
            let chosen = choose_jobs(ui, repo, &args.sel)?;
            if let Some(why) = chosen.nothing {
                println!("{why}: nothing to plan");
                return Ok(Exit::Ok.into());
            }
            let jobs = chosen.jobs;
            if args.ids {
                for job in &jobs {
                    println!("{}", job.id());
                }
            } else if args.verbose {
                println!("root: {}", repo.root.display());
                for job in &jobs {
                    print_plan(ui, job.as_ref(), &cache);
                }
            } else {
                print_plan_tree(ui, &jobs, &cache);
            }
            if args.explain {
                print_left_out(ui, &chosen.left_out);
            }
            Ok(Exit::Ok.into())
        }
        Cmd::Run(args) => run(ui, repo, &args, settings),
        Cmd::Report(args) => report(ui, repo, args),
        Cmd::Clean(args) => clean_kept(ui, repo, &args),
        Cmd::Resources(args) => resources(ui, repo, &args, settings),
    }
}

/// Each flow, and the config file a design has for it, if any. New flows
/// are added here, and `doris flows` gains a column and a tree branch.
fn design_flows(d: &Design) -> [(Flow, Option<&PathBuf>); 5] {
    Flow::ALL.map(|flow| {
        let file = match flow {
            Flow::Testrig => d.testrig.as_ref().map(|f| &f.file),
            Flow::Lint => d.lint.as_ref().map(|f| &f.file),
            Flow::Fpga => d.fpga.as_ref().map(|f| &f.file),
            Flow::Cdc | Flow::Rdc => flow
                .crossing()
                .and_then(|k| crossing::config_of(d, k))
                .map(|f| &f.file),
        };
        (flow, file)
    })
}

/// A flow config file as `doris flows -v` shows it: relative to the design
/// file's directory, which it is always under.
fn config_path(ui: &Ui, d: &Design, file: &std::path::Path) -> String {
    match d.file.parent().and_then(|dir| file.strip_prefix(dir).ok()) {
        Some(rel) => rel.display().to_string(),
        None => ui.path(file),
    }
}

/// The columns `text` takes on a terminal: its characters, less any ANSI
/// colour codes.
fn width(text: &str) -> usize {
    let mut n = 0;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            chars.by_ref().find(|&c| c == 'm');
        } else {
            n += 1;
        }
    }
    n
}

/// Lays out rows as columns two spaces apart. The last column is not
/// padded, so no line has trailing spaces.
fn columns(rows: &[Vec<String>]) -> Vec<String> {
    let n = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..n)
        .map(|i| {
            let cells = rows.iter().filter_map(|r| r.get(i));
            cells.map(|c| width(c)).max().unwrap_or(0)
        })
        .collect();
    rows.iter()
        .map(|r| {
            let last = r.len().saturating_sub(1);
            let cells = r.iter().enumerate().map(|(i, c)| {
                if i == last {
                    c.clone()
                } else {
                    format!("{c}{}", " ".repeat(widths[i] - width(c)))
                }
            });
            cells.collect::<Vec<_>>().join("  ")
        })
        .collect()
}

/// `doris flows`: one row per design and one column per flow, holding
/// `yes` or `-`, or with `verbose`, the design file and config file paths.
fn flows_table(ui: &Ui, designs: &[Design], verbose: bool) -> Vec<String> {
    let mut head = vec!["DESIGN".to_owned()];
    if verbose {
        head.push("DESIGN FILE".to_owned());
    }
    head.extend(Flow::ALL.iter().map(|f| f.name().to_uppercase()));
    // A column of tags only for a project that has some.
    let tagged = designs.iter().any(|d| !design_tags(d).is_empty());
    if tagged {
        head.push("TAGS".to_owned());
    }
    let rows = designs.iter().map(|d| {
        let mut row = vec![d.name.clone()];
        if verbose {
            row.push(ui.path(&d.file));
        }
        row.extend(
            design_flows(d)
                .iter()
                .map(|(_, file)| match (file, verbose) {
                    (None, _) => "-".to_owned(),
                    (Some(_), false) => "yes".to_owned(),
                    (Some(f), true) => config_path(ui, d, f),
                }),
        );
        if tagged {
            let tags = design_tags(d);
            row.push(match tags.is_empty() {
                true => "-".to_owned(),
                false => tags.join(","),
            });
        }
        row
    });
    columns(&[head].into_iter().chain(rows).collect::<Vec<_>>())
}

/// A design's tags as `doris flows` shows them: the design file's, then
/// each flow config's as `FLOW:TAG`, since only that flow's jobs have them.
fn design_tags(d: &Design) -> Vec<String> {
    let mut tags = d.tags.clone();
    for flow in Flow::ALL {
        let own = match flow {
            Flow::Testrig => d.testrig.as_ref().map(|c| &c.config.tags),
            Flow::Lint => d.lint.as_ref().map(|c| &c.config.tags),
            Flow::Fpga => d.fpga.as_ref().map(|c| &c.config.tags),
            Flow::Cdc | Flow::Rdc => flow
                .crossing()
                .and_then(|k| crossing::config_of(d, k))
                .map(|c| &c.config.tags),
        };
        for tag in own.into_iter().flatten() {
            if !d.tags.contains(tag) {
                tags.push(format!("{}:{tag}", flow.name()));
            }
        }
    }
    tags
}

/// `doris flows --tree`: each design, with a branch for each flow it
/// `doris flows --tree`: designs nested under the designs that depend on
/// them, each with a branch per flow it configures.
struct DesignTree<'a> {
    designs: &'a [Design],
    index: &'a Cores,
    /// Each design's core, if it names one that was found.
    cores: Vec<Option<&'a Core>>,
    /// The designs each design depends on, through cores that aren't
    /// designs, sorted by name.
    children: Vec<Vec<usize>>,
    /// The designs nothing depends on, in the repo's order.
    roots: Vec<usize>,
}

/// A line of a tree before it is drawn: its label, the note shown with
/// `-v`, and its children.
struct Node {
    label: String,
    /// A second column, already styled: a path, or a step's cache state.
    note: Option<String>,
    children: Vec<Node>,
}

impl<'a> DesignTree<'a> {
    fn new(designs: &'a [Design], index: &'a Cores) -> DesignTree<'a> {
        let cores: Vec<Option<&Core>> = designs
            .iter()
            .map(|d| match index.resolve(d.core.as_deref()?) {
                Resolved::Core(c) => Some(c),
                _ => None,
            })
            .collect();
        let design_of: BTreeMap<&std::path::Path, usize> = cores
            .iter()
            .enumerate()
            .filter_map(|(i, c)| Some(((*c)?.file.as_path(), i)))
            .collect();
        let children: Vec<Vec<usize>> = cores
            .iter()
            .map(|core| {
                let Some(core) = core else { return Vec::new() };
                let deps = cores::design_deps(index, core, |c| design_of.contains_key(&*c.file));
                let mut ids: Vec<usize> = deps.iter().map(|c| design_of[&*c.file]).collect();
                ids.sort_by(|&a, &b| designs[a].name.cmp(&designs[b].name));
                ids
            })
            .collect();
        let used: BTreeSet<usize> = children.iter().flatten().copied().collect();
        let mut roots: Vec<usize> = (0..designs.len()).filter(|i| !used.contains(i)).collect();
        // A cycle of designs leaves none of them as a root: show its first.
        if roots.is_empty() && !designs.is_empty() {
            roots.push(0);
        }
        DesignTree {
            designs,
            index,
            cores,
            children,
            roots,
        }
    }

    fn lines(&self, ui: &Ui, all_cores: bool, verbose: bool) -> Vec<String> {
        let mut expanded = BTreeSet::new();
        let mut rows = Vec::new();
        for &r in &self.roots {
            let node = if all_cores {
                self.design_node(ui, r, &mut Vec::new(), Some(&mut expanded))
            } else {
                self.design_node(ui, r, &mut Vec::new(), None)
            };
            draw(ui, &node, "", None, verbose, &mut rows);
        }
        columns(&rows)
    }

    /// A design, its flows, then what it depends on: the designs, or with
    /// `expanded` (the cores already shown), every core.
    fn design_node(
        &self,
        ui: &Ui,
        i: usize,
        path: &mut Vec<usize>,
        expanded: Option<&mut BTreeSet<PathBuf>>,
    ) -> Node {
        let d = &self.designs[i];
        let mut node = Node {
            label: ui.style(Style::Design, &d.name),
            note: Some(ui.style(Style::Dim, &ui.path(&d.file))),
            children: Vec::new(),
        };
        if path.contains(&i) {
            node.label.push_str(&ui.style(Style::Warn, " (cycle)"));
            return node;
        }
        for (flow, file) in design_flows(d) {
            if let Some(file) = file {
                node.children.push(Node {
                    label: ui.style(Style::Flow, &format!("[{}]", flow.name())),
                    note: Some(ui.style(Style::Dim, &config_path(ui, d, file))),
                    children: Vec::new(),
                });
            }
        }
        path.push(i);
        match (expanded, self.cores[i]) {
            (None, _) => {
                for &c in &self.children[i] {
                    let child = self.design_node(ui, c, path, None);
                    node.children.push(child);
                }
            }
            (Some(expanded), Some(core)) => {
                if expanded.insert(core.file.clone()) {
                    node.children
                        .extend(self.core_children(ui, core, path, expanded));
                } else if self.index.deps(core).next().is_some() {
                    node.label.push_str(&ui.style(Style::Dim, " (*)"));
                }
            }
            (Some(_), None) => {}
        }
        path.pop();
        node
    }

    /// The cores `core` depends on, each a design node if it is a design.
    fn core_children(
        &self,
        ui: &Ui,
        core: &Core,
        path: &mut Vec<usize>,
        expanded: &mut BTreeSet<PathBuf>,
    ) -> Vec<Node> {
        // Sorted before any is expanded, so that a core is expanded where
        // it is first shown, and marked `(*)` where it is shown again.
        let mut deps: Vec<(String, Resolved)> = self
            .index
            .deps(core)
            .map(|(reference, resolved)| {
                let label = match &resolved {
                    Resolved::Core(dep) => match self.design_with(dep) {
                        Some(d) => self.designs[d].name.clone(),
                        None => dep.name.clone(),
                    },
                    Resolved::Virtual => format!("{reference} (virtual)"),
                    Resolved::NotFound => format!("{reference} (not found)"),
                };
                (label, resolved)
            })
            .collect();
        deps.sort_by(|a, b| a.0.cmp(&b.0));
        let mut nodes = Vec::new();
        for (label, resolved) in deps {
            let Resolved::Core(dep) = resolved else {
                nodes.push(leaf(ui.style(Style::Warn, &label)));
                continue;
            };
            if let Some(d) = self.design_with(dep) {
                nodes.push(self.design_node(ui, d, path, Some(expanded)));
                continue;
            }
            let mut node = Node {
                label: ui.style(Style::Dim, &label),
                note: Some(ui.style(Style::Dim, &ui.path(&dep.file))),
                children: Vec::new(),
            };
            if expanded.insert(dep.file.clone()) {
                node.children = self.core_children(ui, dep, path, expanded);
            } else if self.index.deps(dep).next().is_some() {
                node.label.push_str(&ui.style(Style::Dim, " (*)"));
            }
            nodes.push(node);
        }
        nodes
    }

    /// The design whose core `core` is, if any.
    fn design_with(&self, core: &Core) -> Option<usize> {
        let same = |c: &Option<&Core>| c.is_some_and(|c| c.file == core.file);
        self.cores.iter().position(same)
    }
}

fn leaf(label: String) -> Node {
    Node {
        label,
        note: None,
        children: Vec::new(),
    }
}

/// Appends `node` and its children as rows: the label drawn with its
/// branch, and with `verbose`, the note. `last` is whether the node is its
/// parent's last child; `None` for a root.
fn draw(
    ui: &Ui,
    node: &Node,
    prefix: &str,
    last: Option<bool>,
    verbose: bool,
    rows: &mut Vec<Vec<String>>,
) {
    let (branch, indent) = match last {
        None => ("", ""),
        Some(false) => ("├── ", "│   "),
        Some(true) => ("└── ", "    "),
    };
    let lines = ui.style(Style::Dim, &format!("{prefix}{branch}"));
    let mut row = vec![format!("{lines}{}", node.label)];
    if let (true, Some(note)) = (verbose, &node.note) {
        row.push(note.clone());
    }
    rows.push(row);
    let prefix = format!("{prefix}{indent}");
    for (i, child) in node.children.iter().enumerate() {
        let last = i + 1 == node.children.len();
        draw(ui, child, &prefix, Some(last), verbose, rows);
    }
}

/// Where a flow's jobs, and its reports, are.
fn flow_dir(repo: &Repo, flow: Flow) -> PathBuf {
    repo.work_dir().join(flow.name())
}

/// Write a flow's reports from its result files, and say where they are.
fn write_reports(ui: &Ui, repo: &Repo, flow: Flow, designs: &[String]) -> Result<()> {
    let dir = flow_dir(repo, flow);
    let written = match flow {
        Flow::Testrig => testrig::report::write(&dir, designs)?,
        Flow::Lint => lint::report::write(&dir, designs)?,
        Flow::Cdc => crossing::report::write(Crossing::Cdc, &dir, designs)?,
        Flow::Rdc => crossing::report::write(Crossing::Rdc, &dir, designs)?,
        Flow::Fpga => fpga::report::write(&dir, designs)?,
    };
    for w in &written.warnings {
        ui.warning(w);
    }
    for page in &written.jobs {
        println!("report: {}", ui.path(page));
    }
    println!("report: {} (all jobs)", ui.path(&written.index));
    if let Some(page) = metrics::RunMetrics::write_page(&dir)? {
        println!("report: {} (metrics of the latest run)", ui.path(&page));
    }
    Ok(())
}

/// Serve the reports. In a checkout, the home page has its latest results
/// and its runs; anywhere else, the runs of every repo in the cache.
fn view_reports(
    start: &Path,
    project: Option<&Path>,
    run: Option<&str>,
    port: u16,
    no_open: bool,
) -> Result<ExitCode> {
    let cache = cache::default_dir()?;
    let path = serve::start_path(&cache, run)?;
    let root = repo::find_root(start, project);
    let site = serve::Site {
        work: root.as_deref().map(repo::work_dir),
        cache,
        repo: root,
    };
    serve::serve(site, port, &path, !no_open)?;
    Ok(Exit::Ok.into())
}

fn report(ui: &Ui, repo: &Repo, args: ReportArgs) -> Result<ExitCode> {
    match (args.cmd, args.flow) {
        (Some(ReportCmd::View { .. }), _) => unreachable!("served before the repo is loaded"),
        (None, Some(flow)) => write_reports(ui, repo, flow, &args.designs)?,
        (None, None) => bail!(
            "`doris report FLOW` writes a flow's reports, and `doris report view` serves them"
        ),
    }
    Ok(Exit::Ok.into())
}

/// Remove the working directories that were kept whole, or with
/// `--dry-run` list them and the space they use.
fn clean_kept(ui: &Ui, repo: &Repo, args: &CleanArgs) -> Result<ExitCode> {
    use clean::Kind;
    // A flow named on its own: its directory. Anything that narrows the
    // choice: the jobs it chooses, planned as `doris run` would plan them,
    // and only their directories are looked in.
    let flow = args.choose.args.first().and_then(|a| Flow::named(a));
    let narrowed = args.choose.narrows();
    let root = match flow {
        Some(flow) if !narrowed => flow_dir(repo, flow),
        _ => repo.work_dir(),
    };
    // With no kind asked for, every kind.
    let any = !(args.failed || args.interrupted || args.debug);
    let wanted = |kind: Kind| {
        any || match kind {
            Kind::Failed => args.failed,
            Kind::Interrupted => args.interrupted,
            Kind::Debug => args.debug,
        }
    };
    let job_dirs: Option<Vec<PathBuf>> = match narrowed {
        true => {
            let sel = Selection {
                choose: args.choose.clone(),
                ..Selection::default()
            };
            let jobs = plan(ui, repo, &sel)?;
            Some(jobs.iter().map(|j| j.work_dir().to_owned()).collect())
        }
        false => None,
    };
    let of_job = |dir: &Path| {
        job_dirs
            .as_ref()
            .is_none_or(|dirs| dirs.iter().any(|d| dir.starts_with(d)))
    };
    // A job a run is running is left alone: the run may be using its kept
    // directories, or about to replace them.
    let (busy, kept): (Vec<clean::Kept>, Vec<clean::Kept>) = clean::kept(&root)
        .into_iter()
        .filter(|k| wanted(k.kind) && of_job(&k.dir))
        .partition(|k| lock::in_use(&k.dir, &root));
    for k in &busy {
        println!(
            "{:<11}  {:>8}  {} (in use by a running doris run; left)",
            k.kind.label(),
            "",
            ui.path(&k.dir)
        );
    }
    let mut total = 0;
    for k in &kept {
        let size = tree::size(&k.dir);
        total += size;
        println!(
            "{:<11}  {:>8}  {}",
            k.kind.label(),
            gc::size(size),
            ui.path(&k.dir)
        );
        if !args.dry_run {
            tree::remove(&k.dir)?;
        }
    }
    let plural = if kept.len() == 1 { "y" } else { "ies" };
    println!(
        "{} {} working director{plural}, {}",
        if args.dry_run {
            "would remove"
        } else {
            "removed"
        },
        kept.len(),
        gc::size(total)
    );
    Ok(Exit::Ok.into())
}

/// A flow and the jobs planned for it.
type FlowJobs = (Flow, Vec<Box<dyn Job>>);

fn requirements(
    jobs: &[Box<dyn Job>],
    limits: &exec::Limits,
    env: &tools::ToolEnv,
) -> Vec<exec::Requirement> {
    exec::requirements(jobs.iter().map(|j| (j.id(), j.steps())), limits, env)
}

/// What a run may use at once, before any `--set`: the machine's own pools
/// are as large as the machine, and the disk pool is the space free in the
/// scratch directory. A commercial tool's pool is one licence per CPU
/// thread, up to 16. Any other pool is not limited until it is given a
/// size.
fn default_limits(repo: &Repo, steps: usize) -> exec::Limits {
    let mut limits = exec::Limits {
        steps,
        pools: BTreeMap::from([(step::THREADS.to_owned(), exec::cpus() as u64)]),
        disk: Some(repo.work_dir()),
        clean: clean::Clean::NOTHING,
        enforce: enforce::Enforce::Off,
        cgroup: None,
        pin: false,
        measure: enforce::Measure::Off,
    };
    // A plugin that does not load is reported when its tool is used.
    for pool in tools::licence_pools().unwrap_or_default() {
        let size = tools::licence_pool_size(exec::cpus() as u64);
        limits.pools.insert(pool, size);
    }
    if let Some(bytes) = exec::total_memory() {
        limits.pools.insert(step::MEMORY.to_owned(), bytes);
    }
    limits
}

/// What a run may use at once: the defaults, with the step limit and the
/// pool sizes the settings give.
fn limits(repo: &Repo, settings: &settings::Settings) -> exec::Limits {
    let mut limits = default_limits(repo, settings.jobs_max.unwrap_or_else(exec::cpus));
    limits.enforce = settings.enforce;
    limits.cgroup = settings.cgroup.clone();
    limits.pin = settings.pin;
    limits.measure = settings.measure;
    for (pool, size) in &settings.pools {
        if pool == step::DISK {
            limits.disk = None;
        }
        match size {
            Some(size) => limits.pools.insert(pool.clone(), *size),
            None => limits.pools.remove(pool),
        };
    }
    limits
}

/// `doris settings`: every setting, its value, and where it came from.
/// Pools no layer sizes are the machine's, and are listed as such.
fn print_settings(settings: &settings::Settings) -> ExitCode {
    let mut rows: Vec<Vec<String>> = vec![vec!["KEY".into(), "VALUE".into(), "FROM".into()]];
    for (key, value, origin) in settings.table() {
        rows.push(vec![key, value, origin]);
    }
    let cpus = exec::cpus() as u64;
    let mut machine: Vec<(String, String)> = vec![(step::THREADS.into(), cpus.to_string())];
    if let Some(bytes) = exec::total_memory() {
        machine.push((step::MEMORY.into(), step::amount(step::MEMORY, bytes)));
    }
    machine.push((
        step::DISK.into(),
        "the space free in the scratch directory".into(),
    ));
    for pool in tools::licence_pools().unwrap_or_default() {
        machine.push((pool, tools::licence_pool_size(cpus).to_string()));
    }
    for (pool, value) in machine {
        if !settings.pools.contains_key(&pool) {
            rows.push(vec![format!("pools.{pool}"), value, "machine".into()]);
        }
    }
    rows[1..].sort();
    for line in columns(&rows) {
        println!("{line}");
    }
    Exit::Ok.into()
}

/// For each flow, list each precheck of its jobs: every program they run by
/// name, and every condition a step declares. What passed is listed with
/// how it is met, and what failed with why and the steps that need it.
/// Exits 1 if any failed.
fn check(
    ui: &Ui,
    repo: &Repo,
    flows: &[FlowJobs],
    settings: &settings::Settings,
) -> Result<ExitCode> {
    if flows.is_empty() {
        println!("no design configures a flow; nothing to check");
        return Ok(Exit::Ok.into());
    }
    let limits = limits(repo, settings);
    let env = tools::ToolEnv::host();
    let by_flow: Vec<(Flow, Vec<exec::Requirement>)> = flows
        .iter()
        .map(|(flow, jobs)| (*flow, requirements(jobs, &limits, &env)))
        .collect();
    let width = by_flow
        .iter()
        .flat_map(|(_, reqs)| reqs)
        .map(|r| r.check.to_string().len())
        .max()
        .unwrap_or(0);
    // A check several flows need is listed under each, but counted once.
    let mut checks = std::collections::BTreeSet::new();
    let mut failed = std::collections::BTreeSet::new();
    for (i, (flow, reqs)) in by_flow.iter().enumerate() {
        if i > 0 {
            println!();
        }
        println!("{}", flow.name());
        for r in reqs {
            checks.insert(&r.check);
            let check = r.check.to_string();
            match &r.met {
                Ok(how) => println!("  ok      {check:<width$}  {}", ui.text(how)),
                Err(why) => {
                    failed.insert(&r.check);
                    println!(
                        "  failed  {check:<width$}  {}; needed by {}",
                        ui.text(why),
                        r.needed_by()
                    );
                }
            }
        }
    }
    // A step that needs more of a pool than the settings give it could
    // never start, as `doris run` would say.
    let mut fits = true;
    for (_, jobs) in flows {
        if let Err(e) = limits.check(jobs.iter().map(|j| (j.id(), j.steps()))) {
            ui.error(&e.context("a step can never start; a pool's size is set with `pools.NAME`"));
            fits = false;
        }
    }
    if !failed.is_empty() {
        ui.error(&anyhow::anyhow!(
            "{} of {} prechecks failed; is the project's dev shell active?",
            failed.len(),
            checks.len()
        ));
        return Ok(Exit::Failed.into());
    }
    if !fits {
        return Ok(Exit::Failed.into());
    }
    Ok(Exit::Ok.into())
}

/// Report every problem found loading the config, not just the first.
/// Exits `Failed` if there are errors; warnings alone don't fail, unless
/// `--strict` makes them errors.
fn validate(ui: &Ui, diag: &Diagnostics) -> ExitCode {
    for e in &diag.errors {
        ui.error(e);
    }
    let warned = ui.file_warnings(&diag.warnings);
    // With `--strict` the warnings were printed as errors, so they count as
    // errors.
    let (errors, warnings) = match ui.strict() {
        true => (diag.errors.len() + diag.warnings.len(), 0),
        false => (diag.errors.len(), diag.warnings.len()),
    };
    let plural = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    println!(
        "checked {}: {}, {}",
        plural(diag.checked.len(), "config file"),
        plural(errors, "error"),
        plural(warnings, "warning")
    );
    if diag.errors.is_empty() && warned.is_ok() {
        Exit::Ok.into()
    } else {
        Exit::Failed.into()
    }
}

fn configures(design: &Design, flow: Flow) -> bool {
    match flow {
        Flow::Testrig => design.testrig.is_some(),
        Flow::Lint => design.lint.is_some(),
        Flow::Cdc => design.cdc.is_some(),
        Flow::Rdc => design.rdc.is_some(),
        Flow::Fpga => design.fpga.is_some(),
    }
}

/// Every job of every flow, for every design that configures it, as a plain
/// `doris run FLOW` would plan them.
fn plan_all(ui: &Ui, repo: &Repo) -> Result<Vec<FlowJobs>> {
    let mut flows = Vec::new();
    for flow in Flow::ALL {
        if repo.designs.iter().any(|d| configures(d, flow)) {
            flows.push((flow, plan(ui, repo, &Selection::of(flow, &[]))?));
        }
    }
    Ok(flows)
}

/// The flow a job is of.
fn job_flow(job: &dyn Job) -> Flow {
    Flow::named(&job.attrs().flow).expect("a job is of one of doris's flows")
}

/// The jobs of each flow, in the order of `Flow::ALL`.
fn by_flow(jobs: Vec<Box<dyn Job>>) -> Vec<FlowJobs> {
    let mut grouped: Vec<FlowJobs> = Flow::ALL.map(|f| (f, Vec::new())).into();
    for job in jobs {
        let flow = job_flow(job.as_ref());
        let (_, of_flow) = grouped
            .iter_mut()
            .find(|(f, _)| f.name() == flow.name())
            .expect("every flow is in Flow::ALL");
        of_flow.push(job);
    }
    grouped.retain(|(_, jobs)| !jobs.is_empty());
    grouped
}

/// The jobs a selection chooses.
fn plan(ui: &Ui, repo: &Repo, sel: &Selection) -> Result<Vec<Box<dyn Job>>> {
    Ok(choose_jobs(ui, repo, sel)?.jobs)
}

/// What a selection chose.
#[derive(Default)]
struct Chosen {
    jobs: Vec<Box<dyn Job>>,
    /// Each other job planned, by ID, and why it was left out.
    left_out: Vec<(String, String)>,
    /// Why there is nothing to choose from, such as `--failed` after a run
    /// that passed. A command says it and does nothing.
    nothing: Option<String>,
}

/// Plan every job of the flows a selection names, and choose from them by
/// its designs, job IDs and filters (see `select`).
fn choose_jobs(ui: &Ui, repo: &Repo, sel: &Selection) -> Result<Chosen> {
    let c = &sel.choose;
    // The flow: the first argument, if it names one, or any other that names
    // one and no design.
    let is_design = |a: &str| {
        repo.designs
            .iter()
            .any(|d| d.name == a || d.qualified() == a)
    };
    let at = c
        .args
        .iter()
        .enumerate()
        .position(|(i, a)| Flow::named(a).is_some() && (i == 0 || !is_design(a)));
    let explicit = at.and_then(|i| Flow::named(&c.args[i]));
    let args: Vec<&String> = c
        .args
        .iter()
        .enumerate()
        .filter(|(i, _)| Some(*i) != at)
        .map(|(_, a)| a)
        .collect();

    // The shorthands are includes like any other.
    let mut filters = select::Filters {
        include: c.include.clone(),
        exclude: c.exclude.clone(),
    };
    for top in &c.top {
        filters.include.push(select::Filter::of("top", top)?);
    }
    for tool in &c.tool {
        filters.include.push(select::Filter::of("tool", tool)?);
    }
    if c.shared {
        filters.include.push(select::Filter::of("scope", "shared")?);
    }

    let mut patterns: Vec<select::Pattern> = Vec::new();
    // The designs named exactly, which must configure a chosen flow.
    let mut exact: Vec<&Design> = Vec::new();
    // The flows job IDs start with, and whether a glob starts one.
    let mut id_flows: BTreeSet<&'static str> = BTreeSet::new();
    let mut any_flow = false;
    for a in args {
        if let Some(name) = a.strip_prefix('@') {
            let set =
                repo.filter_sets
                    .get(name)
                    .with_context(|| match repo.filter_sets.is_empty() {
                        true => format!("`{a}`: the project file has no `filters`"),
                        false => {
                            let sets: Vec<String> =
                                repo.filter_sets.keys().map(|k| format!("@{k}")).collect();
                            format!(
                                "`{a}`: no filter set is named `{name}`; the sets are {}",
                                sets.join(", ")
                            )
                        }
                    })?;
            filters.extend(set);
            continue;
        }
        let head = a.split(['/', '@']).next().unwrap_or_default();
        match Flow::named(head).filter(|_| a.len() > head.len()) {
            Some(flow) => {
                if let Some(given) = explicit.filter(|g| g.name() != flow.name()) {
                    bail!(
                        "`{a}` is a job of the {} flow, not of {}",
                        flow.name(),
                        given.name()
                    );
                }
                id_flows.insert(flow.name());
                patterns.push(select::Pattern::job(a)?);
            }
            None if a.contains('@') => {
                if !select::is_glob(head) {
                    bail!("`{a}`: a job ID starts with its flow, such as `lint/{a}`");
                }
                any_flow = true;
                patterns.push(select::Pattern::job(a)?);
            }
            None if select::is_glob(a) => patterns.push(select::Pattern::design_glob(a)?),
            None => {
                let s = repo.find(a)?;
                exact.push(s.design);
                patterns.push(select::Pattern::Design {
                    text: a.clone(),
                    design: s.design.qualified(),
                    context: s.context.map(|t| t.name.clone()),
                });
            }
        }
    }

    // The jobs a run or a file lists are patterns too, exactly.
    let mut listed: Vec<String> = Vec::new();
    if sel.failed {
        let (when, ids) = last_failed(repo, explicit)?;
        if ids.is_empty() {
            return Ok(Chosen {
                nothing: Some(format!("every job of the last run, {when} ago, passed")),
                ..Chosen::default()
            });
        }
        listed.extend(ids);
    }
    if let Some(file) = &sel.jobs_from {
        let text =
            std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        let ids: Vec<String> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_owned)
            .collect();
        if ids.is_empty() {
            bail!("{} lists no job", file.display());
        }
        listed.extend(ids);
    }
    if !listed.is_empty() {
        if !patterns.is_empty() {
            bail!(
                "--failed and --jobs-from choose the jobs: name no design or job, and narrow them with filters"
            );
        }
        for id in &listed {
            let head = id.split('/').next().unwrap_or_default();
            let flow = Flow::named(head)
                .with_context(|| format!("`{id}` is not a job ID: it starts with no flow"))?;
            if explicit.is_none() {
                id_flows.insert(flow.name());
            }
            patterns.push(select::Pattern::listed(id)?);
        }
    }

    // The flows: the one given; else those the job IDs name, if they name
    // only jobs; else every flow a design configures, which `flow`
    // includes narrow.
    let configured: Vec<Flow> = Flow::ALL
        .into_iter()
        .filter(|&f| repo.designs.iter().any(|d| configures(d, f)))
        .collect();
    let flows: Vec<Flow> = match explicit {
        Some(flow) => {
            if !configured.iter().any(|f| f.name() == flow.name()) {
                bail!("no design configures the {} flow", flow.name());
            }
            vec![flow]
        }
        None if !id_flows.is_empty()
            && !any_flow
            && exact.is_empty()
            && patterns
                .iter()
                .all(|p| matches!(p, select::Pattern::Job { .. })) =>
        {
            Flow::ALL
                .into_iter()
                .filter(|f| id_flows.contains(f.name()))
                .collect()
        }
        None => {
            let by_flow: Vec<&select::Filter> =
                filters.include.iter().filter(|f| f.key == "flow").collect();
            let flow_attrs = |f: Flow| select::Attrs {
                flow: f.name().to_owned(),
                ..select::Attrs::default()
            };
            configured
                .into_iter()
                .filter(|&f| {
                    by_flow.is_empty() || by_flow.iter().any(|i| i.matches(&flow_attrs(f)))
                })
                .collect()
        }
    };
    if flows.is_empty() {
        bail!("no design configures a flow the selection chooses");
    }
    let has = |flow: Flow| flows.iter().any(|f| f.name() == flow.name());
    if !has(Flow::Testrig) && (sel.replay || sel.tests.is_some() || sel.seed.is_some()) {
        bail!(
            "--replay, --tests and --seed are TestRIG options, and the selection has no TestRIG job"
        );
    }
    for d in &exact {
        if !flows.iter().any(|&f| configures(d, f)) {
            match explicit {
                Some(f) => bail!("design `{}` has no {} config", d.qualified(), f.name()),
                None => bail!("design `{}` configures no flow", d.qualified()),
            }
        }
    }

    // Plan every job the patterns could match: only the designs named
    // exactly, if every pattern names one; else every design of the flow.
    let only_exact = !patterns.is_empty() && patterns.len() == exact.len();
    let mode = match sel.replay {
        true => Mode::Replay,
        false => Mode::Generate,
    };
    let mut planned: Vec<Box<dyn Job>> = Vec::new();
    for &flow in &flows {
        let designs = repo
            .designs
            .iter()
            .filter(|d| configures(d, flow))
            .filter(|d| !only_exact || exact.iter().any(|e| std::ptr::eq(*e, *d)));
        match flow {
            Flow::Testrig => {
                for d in designs {
                    for job in testrig::plan(repo, d, mode, sel.tests, sel.seed)? {
                        planned.push(Box::new(job));
                    }
                }
            }
            Flow::Lint => {
                let contexts = Contexts::new(repo)?;
                ui.file_warnings(&contexts.warnings)?;
                for d in designs {
                    for job in lint::plan(repo, d, &contexts.of(d))? {
                        planned.push(Box::new(job));
                    }
                }
            }
            Flow::Cdc | Flow::Rdc => {
                let kind = flow.crossing().expect("CDC and RDC are crossing checks");
                let contexts = Contexts::new(repo)?;
                ui.file_warnings(&contexts.warnings)?;
                for d in designs {
                    for job in crossing::plan(repo, d, kind, &contexts.of(d))? {
                        planned.push(Box::new(job));
                    }
                }
            }
            Flow::Fpga => {
                for d in designs {
                    for job in fpga::plan(repo, d)? {
                        planned.push(Box::new(job));
                    }
                }
            }
        }
    }
    // A shared design named in a top's context the top doesn't use.
    for p in &patterns {
        let select::Pattern::Design {
            design,
            context: Some(top),
            ..
        } = p
        else {
            continue;
        };
        if !planned.iter().any(|j| p.matches(j.id(), j.attrs())) {
            bail!("top `{top}` does not use `{design}`: its core does not depend on the design's");
        }
    }

    let mut roles: Vec<&str> = Vec::new();
    for &flow in &flows {
        let of_flow = match flow {
            Flow::Testrig => testrig::ROLES,
            Flow::Lint => lint::ROLES,
            Flow::Cdc => Crossing::Cdc.roles(),
            Flow::Rdc => Crossing::Rdc.roles(),
            Flow::Fpga => fpga::ROLES,
        };
        roles.extend(of_flow.iter().map(|r| r.name));
    }
    let candidates: Vec<select::Candidate> = planned
        .iter()
        .map(|j| select::Candidate {
            id: j.id(),
            attrs: j.attrs(),
        })
        .collect();
    let choice = select::choose(&candidates, &patterns, &filters, &roles)?;
    let left_out = choice
        .left_out
        .iter()
        .map(|(i, why)| (planned[*i].id().to_owned(), why.clone()))
        .collect();
    let kept: BTreeSet<usize> = choice.kept.into_iter().collect();
    let chosen: Vec<Box<dyn Job>> = planned
        .into_iter()
        .enumerate()
        .filter(|(i, _)| kept.contains(i))
        .map(|(_, j)| j)
        .collect();

    let mut directories = BTreeMap::new();
    for job in &chosen {
        if let Some(other) = directories.insert(job.work_dir(), job.id()) {
            bail!(
                "jobs `{other}` and `{}` share working directory {}; give the designs distinct directory names",
                job.id(),
                job.work_dir().display()
            );
        }
    }
    let mut jobs = Vec::new();
    for mut job in chosen {
        if let Some(until) = &sel.until {
            job.stop_after(until)?;
        }
        exec::validate(job.steps())?;
        jobs.push(job);
    }
    Ok(Chosen {
        jobs,
        left_out,
        nothing: None,
    })
}

/// The IDs of the jobs of the last run in this checkout that did not pass,
/// of `flow` if one is given, and how long ago the run started. A job with
/// no result, which did not finish, did not pass. Runs are found by the
/// GC roots they leave in the cache.
fn last_failed(repo: &Repo, flow: Option<Flow>) -> Result<(String, Vec<String>)> {
    let dir = cache::default_dir()?;
    let prefix = flow.map(|f| format!("{}/", f.name()));
    let of_flow = |id: &str| prefix.as_ref().is_none_or(|p| id.starts_with(p.as_str()));
    let last = gc::roots(&dir)
        .into_iter()
        .filter(|r| r.repo == repo.root && r.jobs.iter().any(|j| of_flow(&j.id)))
        .max_by_key(|r| r.time)
        .with_context(|| {
            let of = flow.map(|f| format!(" of the {} flow", f.name())).unwrap_or_default();
            format!("--failed: no run{of} in this checkout is recorded in the cache; a run with --no-cache leaves no record, and `doris gc` drops old ones")
        })?;
    let passed = |j: &gc::RootJob| {
        j.result
            .as_ref()
            .and_then(|r| r.get("outcome"))
            .and_then(|o| o.as_str())
            == Some("passed")
    };
    let ids = last
        .jobs
        .iter()
        .filter(|j| of_flow(&j.id) && !passed(j))
        .map(|j| j.id.clone())
        .collect();
    Ok((gc::age(last.time), ids))
}

/// `doris plan --explain`: each job planned and left out, and why.
/// The jobs no design or job named matches are only counted: they are
/// every other job of the flows, and `--explain` is for the filters.
fn print_left_out(ui: &Ui, left_out: &[(String, String)]) {
    let (unnamed, filtered): (Vec<_>, Vec<_>) = left_out
        .iter()
        .partition(|(_, why)| why == select::NOT_NAMED);
    if filtered.is_empty() {
        println!("no job was left out by the filters");
    } else {
        println!("left out by the filters:");
    }
    let rows: Vec<Vec<String>> = filtered
        .iter()
        .map(|(id, why)| vec![format!("  {id}"), ui.style(Style::Dim, why)])
        .collect();
    for line in columns(&rows) {
        println!("{line}");
    }
    if !unnamed.is_empty() {
        let n = unnamed.len();
        let jobs = if n == 1 { "job" } else { "jobs" };
        println!("and {n} other {jobs} of the flows, which no design or job named matches");
    }
}

/// Print the jobs as a tree of their IDs, `FLOW/[TOP/]DESIGN@TOOL`, with
/// each job's steps under it as a tree of what runs after what, and whether
/// each step would run or come from the cache. Ends with a count of jobs
/// and steps.
fn print_plan_tree(ui: &Ui, jobs: &[Box<dyn Job>], cache: &Cache) {
    let (mut cached, mut to_run, mut errors) = (0, 0, 0);
    let mut root = IdTrie::default();
    for job in jobs {
        let statuses = exec::cache_status(job.steps(), cache);
        for status in &statuses {
            match status {
                CacheStatus::Hit(_) => cached += 1,
                CacheStatus::Error(_) => errors += 1,
                _ => to_run += 1,
            }
        }
        let id = job.id();
        let (path, tool) = id.rsplit_once('@').unwrap_or((id, ""));
        let mut segments: Vec<&str> = path.split('/').collect();
        if !tool.is_empty() {
            segments.push(tool);
        }
        let leaf = root.insert(&segments);
        leaf.steps = step_tree(ui, job.steps(), &statuses);
    }
    let mut rows = Vec::new();
    for (name, child) in root.children {
        let node = child.into_node(ui, &name, 0);
        draw(ui, &node, "", None, true, &mut rows);
    }
    for line in columns(&rows) {
        println!("{line}");
    }
    let plural = |n: usize, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
    let mut total = format!(
        "{}, {}: {to_run} will run, {cached} cached",
        plural(jobs.len(), "job"),
        plural(cached + to_run + errors, "step"),
    );
    if errors > 0 {
        total.push_str(&format!(", {errors} with no cache key"));
    }
    println!("{total}");
    let hint = "`doris plan -v` shows each step's command, inputs and outputs";
    println!("{}", ui.style(Style::Dim, hint));
}

/// Job IDs split at `/` and `@`, each part a level, in the order the jobs
/// were planned. A job's steps hang off its last part.
#[derive(Default)]
struct IdTrie {
    children: Vec<(String, IdTrie)>,
    steps: Vec<Node>,
}

impl IdTrie {
    fn insert(&mut self, segments: &[&str]) -> &mut IdTrie {
        let Some((first, rest)) = segments.split_first() else {
            return self;
        };
        let i = match self.children.iter().position(|(n, _)| n == first) {
            Some(i) => i,
            None => {
                self.children.push((first.to_string(), IdTrie::default()));
                self.children.len() - 1
            }
        };
        self.children[i].1.insert(rest)
    }

    /// The node for this part, `name`, at `depth` (0 for the flow). The
    /// flow and the design, the part before a job's tool, are styled.
    fn into_node(self, ui: &Ui, name: &str, depth: usize) -> Node {
        let design = self.children.iter().any(|(_, c)| !c.steps.is_empty());
        let label = if depth == 0 {
            ui.style(Style::Flow, name)
        } else if design {
            ui.style(Style::Design, name)
        } else {
            name.to_owned()
        };
        let mut children: Vec<Node> = self
            .children
            .into_iter()
            .map(|(n, c)| c.into_node(ui, &n, depth + 1))
            .collect();
        children.extend(self.steps);
        Node {
            label,
            note: None,
            children,
        }
    }
}

/// A job's steps as a tree: each step under the step it runs after. A
/// step that runs after several, none of which run after another, is put
/// under the last of them and its note names the others.
fn step_tree(ui: &Ui, steps: &[Step], statuses: &[CacheStatus]) -> Vec<Node> {
    let index: BTreeMap<&str, usize> = steps
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name.as_str(), i))
        .collect();
    // Every step each step runs after, directly or not.
    let mut before: Vec<Option<BTreeSet<usize>>> = vec![None; steps.len()];
    fn ancestors(
        i: usize,
        steps: &[Step],
        index: &BTreeMap<&str, usize>,
        memo: &mut Vec<Option<BTreeSet<usize>>>,
    ) -> BTreeSet<usize> {
        if let Some(a) = &memo[i] {
            return a.clone();
        }
        // Mark as seen first, so a cycle ends instead of recursing.
        memo[i] = Some(BTreeSet::new());
        let mut all = BTreeSet::new();
        for d in &steps[i].deps {
            if let Some(&j) = index.get(d.as_str()) {
                all.insert(j);
                all.extend(ancestors(j, steps, index, memo));
            }
        }
        memo[i] = Some(all.clone());
        all
    }
    let mut parent: Vec<Option<usize>> = vec![None; steps.len()];
    let mut also: Vec<Vec<&str>> = vec![Vec::new(); steps.len()];
    for (i, s) in steps.iter().enumerate() {
        let direct: Vec<usize> = s
            .deps
            .iter()
            .filter_map(|d| index.get(d.as_str()).copied())
            .collect();
        // Leave out a dep that another dep already runs after.
        let mut nearest: Vec<usize> = direct
            .iter()
            .copied()
            .filter(|&d| {
                !direct
                    .iter()
                    .any(|&o| o != d && ancestors(o, steps, &index, &mut before).contains(&d))
            })
            .collect();
        nearest.sort_unstable();
        nearest.dedup();
        if let Some(p) = nearest.pop() {
            parent[i] = Some(p);
            also[i] = nearest.iter().map(|&j| steps[j].name.as_str()).collect();
        }
    }
    fn build(
        ui: &Ui,
        i: usize,
        steps: &[Step],
        statuses: &[CacheStatus],
        parent: &[Option<usize>],
        also: &[Vec<&str>],
    ) -> Node {
        let mut note = match &statuses[i] {
            CacheStatus::Hit(_) => ui.style(Style::Dim, "cached"),
            CacheStatus::Miss(_) | CacheStatus::Unknown => "will run".to_owned(),
            CacheStatus::Volatile => "will run (volatile)".to_owned(),
            CacheStatus::Error(e) => {
                ui.style(Style::Warn, &format!("no cache key: {}", ui.text(e)))
            }
        };
        if !also[i].is_empty() {
            let text = format!(" (also after {})", also[i].join(", "));
            note.push_str(&ui.style(Style::Dim, &text));
        }
        Node {
            label: steps[i].name.clone(),
            note: Some(note),
            children: (0..steps.len())
                .filter(|&c| parent[c] == Some(i))
                .map(|c| build(ui, c, steps, statuses, parent, also))
                .collect(),
        }
    }
    (0..steps.len())
        .filter(|&i| parent[i].is_none())
        .map(|i| build(ui, i, steps, statuses, &parent, &also))
        .collect()
}

/// What one part of a step holds, and the tool it runs, for `plan`.
fn part_holds(inv: &step::Invocation) -> String {
    let all = exec::cpus() as u64;
    let mut holds = vec![format!("threads={}", inv.granted(all).clamp(1, all.max(1)))];
    holds.extend(
        inv.resources
            .iter()
            .map(|(pool, n)| format!("{pool}={}", step::amount(pool, *n))),
    );
    let tool = inv
        .tool_name()
        .map_or(String::new(), |t| format!(" (runs {t})"));
    format!("{}{tool}", holds.join(", "))
}

/// Print a job's steps, and whether each would run or come from the cache.
fn print_plan(ui: &Ui, job: &dyn Job, cache: &Cache) {
    let rel = |p: &std::path::Path| ui.path(p);
    let cmd = |inv| ui.command(inv);
    println!("{}", job.id());
    let statuses = exec::cache_status(job.steps(), cache);
    for (s, status) in job.steps().iter().zip(&statuses) {
        let mut flags = Vec::new();
        flags.push(match status {
            CacheStatus::Hit(_) => "cached".to_owned(),
            CacheStatus::Miss(_) => "will run".to_owned(),
            CacheStatus::Volatile => "will run".to_owned(),
            CacheStatus::Unknown => "depends on steps that will run".to_owned(),
            CacheStatus::Error(e) => format!("no cache key: {}", ui.text(e)),
        });
        if !s.deps.is_empty() {
            flags.push(format!("after {}", s.deps.join(", ")));
        }
        if s.volatile {
            flags.push("volatile".into());
        }
        let holds: Vec<String> = s
            .resources(exec::cpus() as u64)
            .iter()
            .map(|(pool, n)| format!("{pool}={}", step::amount(pool, *n)))
            .collect();
        flags.push(format!("holds {}", holds.join(", ")));
        if let Some(t) = s.timeout {
            flags.push(format!("timeout {}", humantime::format_duration(t)));
        }
        let flags = if flags.is_empty() {
            String::new()
        } else {
            format!(" ({})", flags.join("; "))
        };
        println!("  {}{flags}", s.name);
        println!("    dir:     {}", rel(&s.dir));
        if let CacheStatus::Hit(key) | CacheStatus::Miss(key) = status {
            println!("    key:     {key}");
        }
        for i in &s.inputs {
            println!("    input {}: {}", i.name, rel(&i.path));
        }
        match &s.action {
            Action::Exec(inv) => {
                if let Some(cwd) = &inv.cwd {
                    println!("    cwd:     {}", rel(cwd));
                }
                println!("    command: {}", cmd(inv));
                // With services, what each part holds: the step holds the sum.
                if !s.services.is_empty() {
                    println!("    holds:   {}", part_holds(inv));
                }
            }
            Action::InProcess(_) => println!("    command: (in-process)"),
            // A cache unit: what each of its children runs, and what the
            // children of a unit in it run.
            Action::Unit(children) | Action::Group(children) => {
                fn show(ui: &Ui, children: &[Step], prefix: &str) {
                    for child in children {
                        let name = format!("{prefix}{}", child.name);
                        match &child.action {
                            Action::Exec(inv) => println!("    child {name}: {}", ui.command(inv)),
                            Action::InProcess(_) => println!("    child {name}: (in-process)"),
                            Action::Unit(inner) | Action::Group(inner) => {
                                println!("    child {name}: (cache unit)");
                                show(ui, inner, &format!("{name}/"));
                            }
                        }
                    }
                }
                show(ui, children, "");
            }
        }
        for svc in &s.services {
            let ports: Vec<String> = svc.ports.iter().map(|p| format!("<port:{p}>")).collect();
            println!("    service {} on {}:", svc.name, ports.join(", "));
            if let Some(cwd) = &svc.invocation.cwd {
                println!("      cwd:     {}", rel(cwd));
            }
            println!("      command: {}", cmd(&svc.invocation));
            println!("      holds:   {}", part_holds(&svc.invocation));
        }
        for o in &s.outputs {
            println!("    output {}: {}", o.name, rel(&o.path));
        }
    }
}

/// Which steps `--rerun` and `--no-cache` run whether they are cached or
/// not. A name no selected job has a step of is an error.
fn rerun(args: &RunArgs, jobs: &[Box<dyn Job>]) -> Result<cache::Rerun> {
    let names = match &args.rerun {
        _ if args.no_cache => return Ok(cache::Rerun::All),
        None => return Ok(cache::Rerun::Nothing),
        Some(names) if names.is_empty() => return Ok(cache::Rerun::All),
        Some(names) => names,
    };
    let known: BTreeSet<&str> = jobs
        .iter()
        .flat_map(|j| j.steps())
        .map(|s| s.name.as_str())
        .collect();
    for name in names {
        if !known.contains(name.as_str()) {
            bail!(
                "--rerun: no selected job has a step named `{name}`; the steps are {}",
                known
                    .iter()
                    .map(|n| format!("`{n}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    Ok(cache::Rerun::Steps(names.iter().cloned().collect()))
}

fn run(ui: &Ui, repo: &Repo, args: &RunArgs, settings: &settings::Settings) -> Result<ExitCode> {
    let (gc_settings, dirs) = (&settings.gc, &settings.dirs);
    let chosen = choose_jobs(ui, repo, &args.sel)?;
    if let Some(why) = chosen.nothing {
        println!("{why}: nothing to run");
        return Ok(Exit::Ok.into());
    }
    let jobs = chosen.jobs;
    // The flows the run has jobs of, in the order of `Flow::ALL`.
    let flows: Vec<Flow> = Flow::ALL
        .into_iter()
        .filter(|f| jobs.iter().any(|j| j.attrs().flow == f.name()))
        .collect();
    let rerun = rerun(args, &jobs)?;
    // Working directories that were kept whole long ago are not worth
    // their space.
    if let Some(age) = dirs.work_max_age {
        let removed = clean::remove_older_than(&repo.work_dir(), age);
        if removed > 0 {
            ui.line(&format!(
                "removed {removed} working director{} kept for more than {}",
                if removed == 1 { "y" } else { "ies" },
                humantime::format_duration(age)
            ));
        }
    }
    let mut limits = limits(repo, settings);
    // A debug run keeps everything. Otherwise a step that passed leaves
    // its outputs, and one that failed is kept unless the settings say not.
    limits.clean = match args.debug {
        true => clean::Clean::NOTHING,
        false => clean::Clean {
            passed: true,
            failed: !dirs.keep_failed,
        },
    };
    // A step that needs more of a pool than the pool has could never start.
    limits
        .check(jobs.iter().map(|j| (j.id(), j.steps())))
        .map_err(|e| e.context("a step can never start; a pool's size is set with `pools.NAME`"))?;

    // The same checks as `doris check`, for the whole of the run before any
    // step starts, so a run doesn't start only to fail on a missing tool or
    // variable partway through.
    let tool_env = tools::ToolEnv::host();
    let failed: Vec<_> = requirements(&jobs, &limits, &tool_env)
        .into_iter()
        .filter(|r| r.met.is_err())
        .collect();
    if !failed.is_empty() {
        for r in &failed {
            let why = r.met.as_ref().err().map_or("", String::as_str);
            eprintln!(
                "setup error: {}: {why} (needed by {})",
                r.check,
                r.needed_by()
            );
        }
        bail!(
            "prechecks failed; is the project's dev shell active? `doris check` lists what a run needs"
        );
    }

    // Each job's working directory is this run's until it ends. A job that
    // another run in this checkout holds is waited for; other jobs run
    // alongside it. This comes before the interrupt handler, so Ctrl-C
    // still ends a run that is waiting.
    let _jobs_held = lock::JobLocks::take(jobs.iter().map(|j| j.work_dir()), |dir| {
        ui.line(&format!(
            "waiting for another doris run of {} to finish",
            ui.path(dir)
        ))
    })?;
    for job in &jobs {
        lock::claim_job(job.work_dir(), job.id())?;
    }
    ctrlc::set_handler(|| {
        eprintln!("\ninterrupted: stopping running steps");
        exec::INTERRUPTED.store(true, Ordering::SeqCst);
    })?;

    let mut cache = Cache::open(&repo.root, false)?;
    cache.debug = args.debug;
    cache.rerun = rerun;
    cache.store = !(args.no_store || args.no_cache);
    // The root is on disk before the first step, and each entry the run
    // uses is added as it goes, so a collection never deletes them.
    let job_ids = jobs.iter().map(|j| j.id().to_owned());
    // A run that uses no entry has none to keep.
    let live = (!args.no_cache)
        .then(|| gc::LiveRoot::start(cache.dir(), &repo.root, std::env::args().collect(), job_ids));
    match live {
        None => {}
        Some(Ok(live)) => cache.live = Some(live),
        Some(Err(e)) => ui.warning(&format!(
            "this run has no GC root, so `doris gc` may delete its cache entries: {e:#}"
        )),
    }
    let mut worst = Outcome::Passed;
    let mut unwritten = None;

    // Every job's steps are scheduled together. A job's result is written
    // as soon as its last step ends, while other jobs are still running.
    let graphs: Vec<exec::JobSteps> = jobs
        .iter()
        .map(|j| exec::JobSteps {
            label: j.id(),
            steps: j.steps(),
        })
        .collect();
    let mut finish = |j: usize, reports: &[exec::StepReport]| {
        let job = &jobs[j];
        let (outcome, path) = match job.write_result(repo, reports, &tool_env) {
            Ok(written) => written,
            Err(e) => {
                unwritten.get_or_insert(e.context(format!("writing the result of {}", job.id())));
                return;
            }
        };
        let note = job.note().map(|n| format!("{n}; ")).unwrap_or_default();
        ui.line(&format!(
            "{}: {} ({note}result: {})",
            job.id(),
            outcome.label(),
            ui.path(&path)
        ));
        if outcome.severity() > worst.severity() {
            worst = outcome;
        }
        // The root keeps the result, so the run's report can be made for
        // as long as the root lives, whatever later runs do to the scratch
        // directory.
        if let Some(live) = &cache.live {
            let kept = std::fs::read(&path)
                .map_err(anyhow::Error::from)
                .and_then(|json| live.set_result(job.id(), &json));
            if let Err(e) = kept {
                ui.warning(&format!(
                    "the result of {} is not kept with the run's GC root: {e:#}",
                    job.id()
                ));
            }
        }
    };
    let ran = exec::run(ui, &graphs, &limits, Some(&cache), &mut finish);
    if let Some(e) = unwritten {
        return Err(e);
    }
    // What the scheduler measured of the run. Metrics that can't be
    // written don't change the result.
    let ids: Vec<&str> = jobs.iter().map(|j| j.id()).collect();
    let measured = metrics::RunMetrics::new(&ids, &ran, std::env::args().collect());
    for line in measured.summary() {
        println!("{line}");
    }
    // Each flow's directory has the metrics of its latest run: a run of
    // several flows writes them to each.
    for &flow in &flows {
        let file = flow_dir(repo, flow).join(metrics::FILE);
        match measured.write(&file) {
            Ok(()) => println!("metrics: {}", ui.path(&file)),
            Err(e) => ui.warning(&format!("no metrics written: {e:#}")),
        }
    }
    // Kept with the run's GC root as the results are, so the run's metrics
    // page can be made whatever later runs do to the scratch directory.
    if let Some(live) = &cache.live {
        let kept = serde_json::to_vec(&measured)
            .map_err(anyhow::Error::from)
            .and_then(|json| live.set_metrics(&json));
        if let Err(e) = kept {
            ui.warning(&format!(
                "the metrics are not kept with the run's GC root: {e:#}"
            ));
        }
    }
    // What each step used is kept, for `doris resources`. Measurements
    // that can't be kept don't change the result either.
    if let Some(dir) = &settings.measurements.dir {
        keep_measurements(ui, repo, &jobs, &measured, dir);
    }
    // Nor does a report that can't be written. The metrics page is made
    // from the metrics file, so the reports come after it.
    for &flow in &flows {
        let designs: Vec<String> = jobs
            .iter()
            .filter(|j| j.attrs().flow == flow.name())
            .map(|j| j.design().to_owned())
            .collect();
        if let Err(e) = write_reports(ui, repo, flow, &designs) {
            ui.warning(&format!("no {} report written: {e:#}", flow.name()));
        }
    }

    // The run is over: let go of the cache, and collect if the settings
    // say a run should. A collection that fails doesn't change the result.
    let root = cache.live.take().map(|live| live.id());
    if gc_settings.auto != gc::Auto::Off {
        let options = gc::Options {
            dry_run: false,
            age: gc_settings.auto == gc::Auto::AgeSize,
            current: root.as_deref(),
            // Other runs are using the cache; one of them can collect.
            wait: false,
        };
        match gc::collect(cache.dir(), gc_settings, &options) {
            Ok(Some(report)) if report.before > report.after || report.over.is_some() => {
                print_collection("removed", &report)
            }
            Ok(_) => {}
            Err(e) => ui.warning(&format!("cache not collected: {e:#}")),
        }
    }
    Ok(match worst {
        Outcome::Passed => Exit::Ok.into(),
        Outcome::Failed(_) => Exit::Failed.into(),
        _ => Exit::Error.into(),
    })
}

/// Add a run's measurements to the store at `dir`: a record of each step
/// that ran a process. A run that ran none adds nothing.
fn keep_measurements(
    ui: &Ui,
    repo: &Repo,
    jobs: &[Box<dyn Job>],
    measured: &metrics::RunMetrics,
    dir: &Path,
) {
    let mut records = Vec::new();
    for (job, j) in jobs.iter().zip(&measured.jobs) {
        let config = job.config();
        let of = measurements::JobOf {
            flow: job_flow(job.as_ref()).name(),
            design: job.design(),
            id: job.id(),
            config: config.strip_prefix(&repo.root).unwrap_or(config).to_owned(),
        };
        records.extend(measurements::records(&of, &j.steps));
    }
    if records.is_empty() {
        return;
    }
    let file = measurements::RunFile::new(measurements::Origin::of(&repo.root), records);
    match file.write(dir) {
        Ok(path) => println!("measurements: {}", ui.path(&path)),
        Err(e) => ui.warning(&format!("no measurements kept: {e:#}")),
    }
}

/// The store, or an error that says it is off.
fn measurement_dir(settings: &settings::Settings) -> Result<&Path> {
    settings
        .measurements
        .dir
        .as_deref()
        .context("`measurements.dir` is `off`, so no measurements are kept")
}

fn measurements_cmd(cmd: MeasurementsCmd, settings: &settings::Settings) -> Result<ExitCode> {
    let dir = measurement_dir(settings)?;
    match cmd {
        MeasurementsCmd::Import { files } => {
            let (added, present) = measurements::import(dir, &files)?;
            let mut line = format!("imported {added} file{}", if added == 1 { "" } else { "s" });
            if present > 0 {
                line.push_str(&format!("; {present} already in the store"));
            }
            println!("{line} ({})", dir.display());
        }
    }
    Ok(Exit::Ok.into())
}

/// `doris resources`: what each step of each flow config should hold, from
/// the measurements of this repo's runs.
fn resources(
    ui: &Ui,
    repo: &Repo,
    args: &ResourcesArgs,
    settings: &settings::Settings,
) -> Result<ExitCode> {
    let dir = measurement_dir(settings)?;
    let sel = Selection::of(args.flow, &args.designs);
    let jobs = plan(ui, repo, &sel)?;
    let rel = |p: &Path| p.strip_prefix(&repo.root).unwrap_or(p).to_owned();

    // The parts of each flow config's steps, each step's command and each
    // service, with the tool each runs: what is measured. A value is
    // suggested for each part and tool, as `resources.PART@TOOL` sets it.
    let mut steps: BTreeMap<PathBuf, BTreeSet<(String, Option<String>)>> = BTreeMap::new();
    // The parts that are services: their disk is the step's.
    let mut services: BTreeSet<String> = BTreeSet::new();
    for job in &jobs {
        let mut parts = Vec::new();
        for s in job.steps() {
            for (svc, inv) in s.parts() {
                let key = svc.map_or(s.name.clone(), |svc| format!("{}.{svc}", s.name));
                if svc.is_some() {
                    services.insert(key.clone());
                }
                parts.push((key, inv.tool_name().map(str::to_owned)));
            }
        }
        steps.entry(rel(job.config())).or_default().extend(parts);
    }
    let empty = config::Resources::new();
    let configured = |file: &Path| -> &config::Resources {
        repo.designs
            .iter()
            .find_map(|d| match args.flow {
                Flow::Lint => d
                    .lint
                    .as_ref()
                    .filter(|f| rel(&f.file) == file)
                    .map(|f| &f.config.resources),
                Flow::Testrig => d
                    .testrig
                    .as_ref()
                    .filter(|f| rel(&f.file) == file)
                    .map(|f| &f.config.resources),
                Flow::Fpga => d
                    .fpga
                    .as_ref()
                    .filter(|f| rel(&f.file) == file)
                    .map(|f| &f.config.resources),
                Flow::Cdc | Flow::Rdc => args
                    .flow
                    .crossing()
                    .and_then(|k| crossing::config_of(d, k))
                    .filter(|f| rel(&f.file) == file)
                    .map(|f| &f.config.resources),
            })
            .unwrap_or(&empty)
    };

    let (mut runs, unreadable) = measurements::load(dir);
    for e in &unreadable {
        ui.warning(&format!("skipped {e}"));
    }
    let here = measurements::Origin::of(&repo.root);
    runs.retain(|r| here.same_repo(&r.repo));
    runs.sort_by_key(|r| r.time);
    type Part = (PathBuf, String, Option<String>);
    let mut records: BTreeMap<Part, Vec<&measurements::Record>> = BTreeMap::new();
    for run in &runs {
        for r in run.records.iter().filter(|r| r.flow == args.flow.name()) {
            records
                .entry((r.config.clone(), measurements::part_key(r), r.tool.clone()))
                .or_default()
                .push(r);
        }
    }

    let head = [
        "CONFIG",
        "STEP",
        "POOL",
        "NOW",
        "SUGGESTED",
        "RECORDS",
        "FROM",
    ];
    let mut rows = vec![head.map(String::from).to_vec()];
    let rules = settings.measurements.rules;
    let (mut suggested, mut unmeasured) = (0, 0);
    for (file, names) in &steps {
        let now = configured(file);
        let mut first = true;
        // Each suggested value, by its key and pool.
        let mut taken: BTreeMap<(String, &str), u64> = BTreeMap::new();
        // Each part with its tools, in the order of the parts' names.
        let mut by_step: BTreeMap<&str, Vec<Option<&str>>> = BTreeMap::new();
        for (name, tool) in names {
            by_step.entry(name).or_default().push(tool.as_deref());
        }
        for (name, tools) in by_step {
            let mut per_tool = Vec::new();
            let mut measured = 0;
            for tool in tools {
                let recs = records
                    .get(&(file.clone(), name.to_owned(), tool.map(str::to_owned)))
                    .map_or(&[][..], Vec::as_slice);
                measured = measured.max(recs.len());
                let held = flows::held(now, name, tool);
                per_tool.push((
                    tool.map(str::to_owned),
                    measurements::suggest(recs, &held, rules),
                ));
            }
            let found = measurements::combine(
                name,
                &per_tool,
                &now.get(name).cloned().unwrap_or_default(),
                rules,
            );
            let found: Vec<_> = found
                .into_iter()
                .filter(|(_, s)| !(s.pool == step::DISK && services.contains(name)))
                .collect();
            // A step with too few records and nothing set has one row.
            let bare = found
                .iter()
                .all(|(_, s)| s.value.is_none() && s.now.is_none());
            let found = match bare && measured < rules.min_samples {
                true => {
                    unmeasured += 1;
                    let s = found[0].1.clone();
                    vec![(name.to_owned(), measurements::Suggestion { pool: "-", ..s })]
                }
                false => found,
            };
            for (key, s) in &found {
                if let Some(v) = s.value {
                    taken.insert((key.clone(), s.pool), v);
                }
            }
            let mut last_key = String::new();
            for (key, s) in found {
                let show = |v: u64| match s.pool {
                    step::THREADS => v.to_string(),
                    _ => measurements::config_size(v),
                };
                suggested += usize::from(s.value.is_some());
                rows.push(vec![
                    if first {
                        file.display().to_string()
                    } else {
                        String::new()
                    },
                    if key != last_key {
                        key.clone()
                    } else {
                        String::new()
                    },
                    s.pool.to_owned(),
                    s.now.map_or("-".to_owned(), show),
                    s.value.map_or("-".to_owned(), show),
                    s.samples.to_string(),
                    s.why,
                ]);
                last_key = key;
                first = false;
            }
        }
        let of_file: Vec<&dyn Job> = jobs
            .iter()
            .filter(|j| rel(j.config()) == *file)
            .map(|j| j.as_ref())
            .collect();
        rows.extend(step_totals(&of_file, &taken));
    }
    for line in columns(&rows) {
        println!("{line}");
    }
    let total: usize = records.values().map(Vec::len).sum();
    let plural = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    println!(
        "{} to change, from {} of {} in {}",
        plural(suggested, "value"),
        plural(total, "record"),
        plural(runs.len(), "run"),
        dir.display()
    );
    if unmeasured > 0 {
        println!(
            "{} with too few records to suggest anything for: each needs {}",
            match unmeasured {
                1 => "1 step or service".to_owned(),
                n => format!("{n} steps and services"),
            },
            plural(rules.min_samples, "record")
        );
    }
    Ok(Exit::Ok.into())
}

/// For each step of `jobs` with services, what it holds in all, as rows of
/// `doris resources`: its threads and memory now, the sum of its parts', and
/// with the values in `taken`, by key and pool, put in the config. Jobs whose
/// parts run other tools may hold other totals: each different total has
/// rows of its own, naming the jobs by their tools.
fn step_totals(jobs: &[&dyn Job], taken: &BTreeMap<(String, &str), u64>) -> Vec<Vec<String>> {
    /// One pool's total: now, with the suggestions, and the parts with no
    /// value either way.
    type Total = (&'static str, Option<u64>, Option<u64>, Vec<String>);
    let all = exec::cpus() as u64;
    // Each step's totals, and the jobs that have them, in the order seen.
    let mut found: Vec<(String, Vec<Total>, Vec<String>)> = Vec::new();
    for job in jobs {
        let label = job.id().rsplit_once('@').map_or(job.id(), |(_, t)| t);
        for s in job.steps().iter().filter(|s| !s.services.is_empty()) {
            let mut totals = Vec::new();
            for pool in [step::MEMORY, step::THREADS] {
                let (mut now, mut then, mut missing) = (None::<u64>, None::<u64>, Vec::new());
                for (svc, inv) in s.parts() {
                    let key = svc.map_or(s.name.clone(), |svc| format!("{}.{svc}", s.name));
                    let held = match pool {
                        step::THREADS => Some(inv.granted(all).clamp(1, all.max(1))),
                        _ => inv.resources.iter().find(|(p, _)| p == pool).map(|p| p.1),
                    };
                    // The part's value is under its tool's key, or its own.
                    let suggested = inv
                        .tool_name()
                        .and_then(|t| taken.get(&(format!("{key}@{t}"), pool)))
                        .or_else(|| taken.get(&(key.clone(), pool)))
                        .copied();
                    if let Some(v) = held {
                        now = Some(now.unwrap_or(0) + v);
                    }
                    match suggested.or(held) {
                        Some(v) => then = Some(then.unwrap_or(0) + v),
                        None => missing.push(key),
                    }
                }
                totals.push((pool, now, then, missing));
            }
            match found
                .iter_mut()
                .find(|(name, t, _)| *name == s.name && *t == totals)
            {
                Some((_, _, labels)) => labels.push(label.to_owned()),
                None => found.push((s.name.clone(), totals, vec![label.to_owned()])),
            }
        }
    }
    let mut rows = Vec::new();
    for (i, (name, totals, labels)) in found.iter().enumerate() {
        // Named only where a step's jobs differ.
        let several = found.iter().filter(|(n, _, _)| n == name).count() > 1;
        let first_of_step = i == 0 || found[i - 1].0 != *name;
        for (j, (pool, now, then, missing)) in totals.iter().enumerate() {
            let show = |v: u64| match *pool {
                step::THREADS => v.to_string(),
                _ => measurements::config_size(v),
            };
            let mut from = match (j, several) {
                (0, true) => format!("the sum of its parts, for {}", labels.join(", ")),
                _ => "the sum of its parts".to_owned(),
            };
            if then.is_none() {
                from.push_str(": none of them holds any");
            } else if !missing.is_empty() {
                from.push_str(&format!("; nothing for {}", missing.join(", ")));
            }
            rows.push(vec![
                String::new(),
                match (first_of_step, j) {
                    (true, 0) => format!("{name} in all"),
                    _ => String::new(),
                },
                (*pool).to_owned(),
                now.map_or("-".to_owned(), show),
                then.filter(|&t| Some(t) != *now)
                    .map_or("-".to_owned(), show),
                String::new(),
                from,
            ]);
        }
    }
    rows
}

/// `branch @ commit` for a root, with `*` if the tree was dirty.
fn revision(root: &gc::Root) -> String {
    let commit = root.commit.as_deref().unwrap_or("-");
    format!(
        "{} @ {}{}",
        root.branch.as_deref().unwrap_or("(detached)"),
        commit.get(..10).unwrap_or(commit),
        if root.dirty { "*" } else { "" }
    )
}

fn gc(args: GcArgs, all: &settings::Settings) -> Result<ExitCode> {
    let dir = cache::default_dir()?;
    match args.cmd {
        Some(GcCmd::Roots) => {
            // A root can hold tens of thousands of jobs, so they are only
            // counted here.
            let rows: Vec<[String; 7]> = gc::list(&dir, &all.gc)
                .iter()
                .map(|l| {
                    let state = match (&l.root.pin_name, l.status) {
                        (Some(name), gc::Status::Pinned) => format!("pinned ({name})"),
                        (_, status) => status.label().to_owned(),
                    };
                    [
                        l.root.id.clone(),
                        gc::age(l.root.time),
                        gc::size(l.size),
                        state,
                        revision(&l.root),
                        l.root.jobs.len().to_string(),
                        l.root.repo.display().to_string(),
                    ]
                })
                .collect();
            if rows.is_empty() {
                println!("no GC roots in {}", dir.display());
                return Ok(Exit::Ok.into());
            }
            let head =
                ["ROOT", "AGE", "SIZE", "STATE", "REVISION", "JOBS", "REPO"].map(String::from);
            let width = |i: usize| rows.iter().chain([&head]).map(|r| r[i].len()).max();
            let widths: Vec<usize> = (0..6).map(|i| width(i).unwrap_or(0)).collect();
            for row in [&head].into_iter().chain(&rows) {
                let cells: Vec<String> = (0..6)
                    .map(|i| match i {
                        5 => format!("{:>w$}", row[i], w = widths[i]),
                        _ => format!("{:<w$}", row[i], w = widths[i]),
                    })
                    .collect();
                println!("{}  {}", cells.join("  "), row[6]);
            }
        }
        Some(GcCmd::Pin { root, name }) => {
            let root = gc::pin(&dir, &root, name.as_deref())?;
            match &root.pin_name {
                Some(name) => println!("pinned {} as {name}", root.id),
                None => println!("pinned {}", root.id),
            }
        }
        Some(GcCmd::Unpin { root }) => match gc::unpin(&dir, &root)? {
            Some(root) => println!("unpinned {}", root.id),
            None => println!("{root} is not pinned"),
        },
        None => {
            let mut settings = all.gc.clone();
            if let Some(age) = &args.older_than {
                settings.set(&format!("gc.keep_age={age}"))?;
            }
            if let Some(max) = &args.max_size {
                settings.set(&format!("gc.max_size={max}"))?;
            }
            if args.force {
                settings.set("gc.keep_latest=none")?;
            }
            let options = gc::Options {
                dry_run: args.dry_run,
                age: true,
                current: None,
                wait: true,
            };
            let report = gc::collect(&dir, &settings, &options)?
                .expect("a collection that waits is never turned away");
            let (drop, removed) = match args.dry_run {
                true => ("would drop", "would remove"),
                false => ("dropped", "removed"),
            };
            for path in &report.unreadable {
                eprintln!("warning: {drop} unreadable root {}", path.display());
            }
            for d in &report.dropped {
                println!(
                    "{drop} root {} ({}; {}, {} old)",
                    d.root.id,
                    d.why,
                    revision(&d.root),
                    gc::age(d.root.time)
                );
            }
            print_kept(&report.kept);
            print_collection(removed, &report);
            // Measurements of runs long past are of designs as they were.
            if let (Some(mdir), Some(age)) = (&all.measurements.dir, all.measurements.max_age) {
                let old = measurements::prune(mdir, age, args.dry_run)?;
                if !old.is_empty() {
                    println!(
                        "{removed} {} measurement file{} older than {} from {}",
                        old.len(),
                        if old.len() == 1 { "" } else { "s" },
                        humantime::format_duration(age),
                        mdir.display()
                    );
                }
            }
        }
    }
    Ok(Exit::Ok.into())
}

/// The roots old enough to drop that `keep_latest` kept, each with what it
/// is the newest root of, and how to drop them anyway.
fn print_kept(kept: &[gc::Kept]) {
    const SHOWN: usize = 3;
    for k in kept {
        let what = match k.jobs.len() {
            0 => "the newest run of its branch".to_owned(),
            n => {
                let mut jobs = k.jobs[..n.min(SHOWN)].join(", ");
                if n > SHOWN {
                    jobs.push_str(&format!(" and {} more", n - SHOWN));
                }
                let s = if n == 1 { "" } else { "s" };
                format!("the newest run of {n} job{s} on its branch: {jobs}")
            }
        };
        println!(
            "kept root {} ({}, {} old): {what}",
            k.root.id,
            revision(&k.root),
            gc::age(k.root.time)
        );
    }
    if !kept.is_empty() {
        let s = if kept.len() == 1 { "" } else { "s" };
        println!(
            "gc: kept {} root{s} past the age limit because of gc.keep_latest; \
             --force drops them by age alone",
            kept.len()
        );
    }
}

/// One line on what a collection did, and a warning if it wasn't enough.
fn print_collection(removed: &str, report: &gc::Report) {
    let plural = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "y" } else { "ies" });
    println!(
        "gc: {removed} {} root{} and {}, freeing {}; cache: {}",
        report.dropped.len(),
        if report.dropped.len() == 1 { "" } else { "s" },
        plural(report.entries, "entr"),
        gc::size(report.before - report.after),
        gc::size(report.after)
    );
    if let Some(max) = report.over {
        eprintln!(
            "warning: the cache is still over gc.max_size ({}): what is left is held by pinned roots and by the latest root of each branch or job (gc.keep_latest)",
            gc::size(max)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::FlowConfig;
    use std::path::Path;

    fn design(name: &str, dir: &str, lint: Option<&str>) -> Design {
        Design {
            name: name.to_owned(),
            file: Path::new(dir).join("design.hjson"),
            core: None,
            top: None,
            scope: repo::Scope::Shared,
            mappings: Vec::new(),
            tags: Vec::new(),
            testrig: None,
            lint: lint.map(|f| FlowConfig {
                file: Path::new(dir).join(f),
                config: serde_json::from_str(r#"{"schema": "dv/lint/1"}"#).unwrap(),
            }),
            cdc: None,
            rdc: None,
            fpga: None,
        }
    }

    #[test]
    fn lists_flows_as_a_table_and_a_tree() {
        let ui = Ui::new(Path::new("/repo"));
        let designs = [
            design("aes", "/repo/hw/ip/aes", Some("lint/lint.hjson")),
            design("kmac", "/repo/hw/ip/kmac", None),
        ];
        assert_eq!(
            flows_table(&ui, &designs, false),
            [
                "DESIGN  TESTRIG  LINT  CDC  RDC  FPGA",
                "aes     -        yes   -    -    -",
                "kmac    -        -     -    -    -"
            ]
        );
        assert_eq!(
            flows_table(&ui, &designs, true),
            [
                "DESIGN  DESIGN FILE              TESTRIG  LINT             CDC  RDC  FPGA",
                "aes     hw/ip/aes/design.hjson   -        lint/lint.hjson  -    -    -",
                "kmac    hw/ip/kmac/design.hjson  -        -                -    -    -",
            ]
        );
        // With no cores, every design is a root.
        let cores = Cores::from_texts(&[]);
        assert_eq!(
            DesignTree::new(&designs, &cores).lines(&ui, false, false),
            ["aes", "└── [lint]", "kmac"]
        );
    }

    #[test]
    fn aligns_columns_past_colour_codes() {
        let red = |s: &str| format!("\x1b[31m{s}\x1b[0m");
        let rows = [
            vec![red("ab"), "x".to_owned()],
            vec!["abcd".to_owned(), "y".to_owned()],
        ];
        assert_eq!(
            columns(&rows),
            [format!("{}    x", red("ab")), "abcd  y".to_owned()]
        );
    }

    #[test]
    fn puts_each_step_under_the_nearest_step_it_runs_after() {
        let ui = Ui::new(Path::new("/repo"));
        let step = |name: &str, deps: &[&str]| {
            let f: crate::step::InProcessFn = Box::new(|_| Ok(()));
            deps.iter()
                .fold(Step::in_process(name, "/repo".into(), f), |s, d| s.after(d))
        };
        let steps = [
            step("model", &[]),
            step("filelist", &[]),
            step("flatten", &["filelist"]),
            // `filelist` is left out: `flatten` already runs after it.
            step("build", &["filelist", "flatten"]),
            step("run", &["build", "model"]),
        ];
        let statuses: Vec<CacheStatus> = steps.iter().map(|_| CacheStatus::Unknown).collect();
        let mut rows = Vec::new();
        for node in step_tree(&ui, &steps, &statuses) {
            draw(&ui, &node, "", None, true, &mut rows);
        }
        assert_eq!(
            columns(&rows),
            [
                "model            will run",
                "filelist         will run",
                "└── flatten      will run",
                "    └── build    will run",
                "        └── run  will run (also after model)",
            ]
        );
    }

    #[test]
    fn nests_designs_under_the_designs_that_depend_on_them() {
        let ui = Ui::new(Path::new("/repo"));
        let with_core = |mut d: Design, core: &str| {
            d.core = Some(core.to_owned());
            d
        };
        let designs = [
            with_core(design("aes", "/repo/aes", Some("lint.hjson")), "a:a:aes"),
            with_core(design("kmac", "/repo/kmac", None), "k:k:kmac"),
            with_core(design("top", "/repo/top", Some("lint.hjson")), "t:t:top"),
        ];
        let rtl = |name: &str, deps: &str| {
            format!("name: {name}\nfilesets:\n  rtl:\n    depend: [{deps}]\n")
        };
        let cores = Cores::from_texts(&[
            (
                "/repo/top/top.core",
                &rtl("t:t:top:0.1", "x:x:pkg, k:k:kmac"),
            ),
            ("/repo/pkg.core", &rtl("x:x:pkg", "a:a:aes")),
            ("/repo/aes/aes.core", &rtl("a:a:aes", "x:x:prim")),
            (
                "/repo/kmac/kmac.core",
                &rtl("k:k:kmac", "x:x:prim, n:n:gone"),
            ),
            ("/repo/prim.core", &rtl("x:x:prim", "x:x:leaf")),
            ("/repo/leaf.core", "name: x:x:leaf\n"),
        ]);
        let tree = DesignTree::new(&designs, &cores);
        assert_eq!(
            tree.lines(&ui, false, false),
            ["top", "├── [lint]", "├── aes", "│   └── [lint]", "└── kmac"]
        );
        assert_eq!(
            tree.lines(&ui, false, true),
            [
                "top             top/design.hjson",
                "├── [lint]      lint.hjson",
                "├── aes         aes/design.hjson",
                "│   └── [lint]  lint.hjson",
                "└── kmac        kmac/design.hjson",
            ]
        );
        assert_eq!(
            tree.lines(&ui, true, false),
            [
                "top",
                "├── [lint]",
                "├── kmac",
                "│   ├── n:n:gone (not found)",
                "│   └── x:x:prim",
                "│       └── x:x:leaf",
                "└── x:x:pkg",
                "    └── aes",
                "        ├── [lint]",
                "        └── x:x:prim (*)",
            ]
        );
    }
}
