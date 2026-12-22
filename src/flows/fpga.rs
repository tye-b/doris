// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! FPGA: a design's tests on an FPGA board, run by the project's own command
//! from the developer's working tree. See the book's "FPGA" chapter.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{Resources, RoleTools};
use crate::exec::StepReport;
use crate::flows::{self, Bindings, Role, StepResult, step_results};
use crate::repo::{Design, Repo};
use crate::snapshot::Snapshot;
use crate::step::{Arg, ExitCodes, Invocation, Outcome, Precheck, Stage, Step};
use crate::tools::ToolEnv;
use crate::tops;

mod remote;
pub mod report;

pub const SCHEMA: &str = "dv/fpga/1";

pub const RESULT_SCHEMA: &str = "dv/fpga-result/1";

/// The flow's name, on the command line and in the project file's `tool`.
pub const NAME: &str = "fpga";

/// The flow binds no tools: the project's command runs the tests.
pub const ROLES: &[Role] = &[];

/// The placeholders `command` may use.
const PLACEHOLDERS: &[&str] = &["board", "results"];

/// An FPGA config file, conventionally `fpga.hjson`. It belongs to the
/// design whose `design.hjson` is nearest above it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FpgaConfig {
    /// Checked by `config::load` before the rest is parsed.
    #[allow(dead_code)]
    pub schema: String,
    /// The kind of board the tests run on, such as `cw340`. It follows `@`
    /// in the job's ID.
    pub board: String,
    /// The project's command that runs the tests on the board, from the
    /// repository's root: a program and its arguments. `{board}` is the
    /// board, and `{results}` a directory for the command's results.
    pub command: Vec<String>,
    /// Run on a board elsewhere, through a backend, rather than on one
    /// connected to this machine.
    #[serde(default)]
    pub remote: Option<remote::Remote>,
    /// What steps hold from the resource pools, by step name.
    #[serde(default)]
    pub resources: Resources,
    /// Labels for the design's FPGA jobs, added to the design file's.
    #[serde(default)]
    pub tags: Vec<String>,
}

impl FpgaConfig {
    /// Checks the types can't express. Run at load time, so mistakes are
    /// found by `doris validate`.
    pub fn validate(&self, defaults: Option<&RoleTools>) -> Result<()> {
        flows::bound(NAME, ROLES, &RoleTools::new(), defaults)?;
        crate::config::check_tags(&self.tags)?;
        let ok = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        if self.board.is_empty() || !self.board.chars().all(ok) {
            bail!(
                "board: `{}` is not a board's name: use letters, digits, `-`, `_` and `.`",
                self.board
            );
        }
        check_command("command", &self.command, PLACEHOLDERS)?;
        if let Some(remote) = &self.remote {
            remote.validate()?;
        }
        Ok(())
    }
}

/// Check that `argv`, the config's `key`, has a program and uses only the
/// `allowed` placeholders.
fn check_command(key: &str, argv: &[String], allowed: &[&str]) -> Result<()> {
    if argv.first().is_none_or(|p| p.trim().is_empty()) {
        bail!("{key}: give a program and its arguments");
    }
    for arg in argv {
        // The names between `{` and `}`.
        let names = arg
            .split('{')
            .skip(1)
            .filter_map(|rest| rest.split_once('}').map(|(name, _)| name));
        for name in names {
            if !allowed.contains(&name) {
                let known: Vec<_> = allowed.iter().map(|p| format!("`{{{p}}}`")).collect();
                bail!(
                    "{key}: `{{{name}}}` is not a placeholder; the placeholders are {}",
                    known.join(", ")
                );
            }
        }
    }
    Ok(())
}

/// `arg` with each `{name}` in `values` filled in.
fn fill(arg: &str, values: &[(&str, &str)]) -> String {
    values.iter().fold(arg.to_owned(), |arg, (name, value)| {
        arg.replace(&format!("{{{name}}}"), value)
    })
}

/// The FPGA flow.
pub struct Fpga;

const RUN_STEP: &str = "run";

/// The directory, in the run step's, where the command leaves its results.
const RESULTS_DIR: &str = "results";

pub struct Job {
    id: String,
    design: String,
    /// The FPGA config file.
    config: PathBuf,
    board: String,
    work: PathBuf,
    steps: Vec<Step>,
    /// The step the job was cut short at with `--until`, if it was.
    until: Option<String>,
    attrs: crate::select::Attrs,
}

/// The design's FPGA job.
pub fn plan(repo: &Repo, design: &Design) -> Result<Vec<Job>> {
    let cfg = design
        .fpga
        .as_ref()
        .map(|f| &f.config)
        .with_context(|| format!("design `{}` has no FPGA config", design.name))?;
    flows::plan_jobs(&Fpga, repo, design, cfg, &RoleTools::new())
}

impl flows::Flow for Fpga {
    type Config = FpgaConfig;
    type Job = Job;

    fn name(&self) -> &'static str {
        NAME
    }

    fn roles(&self) -> &'static [Role] {
        ROLES
    }

    fn plan(
        &self,
        repo: &Repo,
        design: &Design,
        cfg: &FpgaConfig,
        tools: &Bindings,
    ) -> Result<Job> {
        plan_job(repo, design, cfg, tools)
    }
}

fn plan_job(repo: &Repo, design: &Design, cfg: &FpgaConfig, tools: &Bindings) -> Result<Job> {
    // `DESIGN@BOARD`: the board is what tells one FPGA job from another.
    let id = format!("{NAME}/{}@{}", design.qualified(), cfg.board);
    let name = format!("{}@{}", tops::dir_name(&design.qualified()), cfg.board);
    let work = repo.work_dir().join(NAME).join(name);

    let mut steps = match &cfg.remote {
        Some(remote) => remote::steps(repo, cfg, remote, &work),
        None => {
            let dir = work.join(RUN_STEP);
            let results = dir.join(RESULTS_DIR);
            let values = [
                ("board", cfg.board.as_str()),
                ("results", &results.to_string_lossy()),
            ];
            let inv = invocation(&cfg.command, &values, &repo.root, &results);
            let run = Step::exec(RUN_STEP, dir, inv).output("results", &results);
            vec![verdict_by_exit(run)]
        }
    };
    flows::apply_resources(&mut steps, &cfg.resources, &[], &[])?;

    Ok(Job {
        id,
        design: design.qualified(),
        config: design
            .fpga
            .as_ref()
            .map(|f| f.file.clone())
            .unwrap_or_default(),
        board: cfg.board.clone(),
        work,
        steps,
        until: None,
        attrs: flows::attrs(NAME, design, None, tools.roles(), &cfg.tags),
    })
}

/// A step that runs a command which tests on a board, whose exit code is its
/// verdict.
fn verdict_by_exit(mut step: Step) -> Step {
    // Never cached: doris can't see what the command reads, so can't tell
    // when an old result still holds.
    step.volatile = true;
    // The exit code is the verdict: any code completes the step...
    step.complete_on = ExitCodes::Any;
    // ...and one other than 0 fails it.
    step.fail_on_exit = Some("the command exited with code {code}".to_owned());
    step
}

/// A config command, `argv`, with its placeholders filled in from `values`,
/// run from `root` so it sees the working tree.
fn invocation(argv: &[String], values: &[(&str, &str)], root: &Path, results: &Path) -> Invocation {
    let (program, args) = argv
        .split_first()
        .expect("a validated command has a program");
    let program = PathBuf::from(fill(program, values));
    // A program by name is looked for on `PATH`; doris checks that itself.
    let mut inv = Invocation::new(&program);
    // A program by path is the repository's: made absolute, and checked
    // for before the run starts.
    if program.components().count() > 1 {
        inv.program = root.join(&program);
        inv.prechecks.push(Precheck::File(inv.program.clone()));
    }
    inv.args = args
        .iter()
        .map(|a| Arg::Lit(fill(a, values).into()))
        .collect();
    inv.cwd = Some(root.to_owned());
    // The command writes its results here, so it must exist first.
    inv.stage.push(Stage::Mkdir(results.to_owned()));
    inv
}

/// A job's result file. The reports are made from this, never from logs.
#[derive(Serialize, Deserialize)]
pub struct FpgaResult {
    pub schema: String,
    pub dut: String,
    pub board: String,
    pub produced_by: String,
    /// The job's tags: the design file's, then the FPGA config's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub timestamp: String,
    pub job: String,
    /// Set when the job was stopped early with `--until`: the result covers
    /// only the steps up to this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// What a remote run was sent. Not there for a local run, or if the
    /// snapshot step did not pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Snapshot>,
    pub steps: Vec<StepResult>,
}

impl flows::Job for Job {
    fn id(&self) -> &str {
        &self.id
    }

    fn attrs(&self) -> &crate::select::Attrs {
        &self.attrs
    }

    fn work_dir(&self) -> &Path {
        &self.work
    }

    fn design(&self) -> &str {
        &self.design
    }

    fn config(&self) -> &Path {
        &self.config
    }

    fn steps(&self) -> &[Step] {
        &self.steps
    }

    fn stop_after(&mut self, step: &str) -> Result<()> {
        flows::prune(&mut self.steps, step)?;
        self.until = Some(step.to_owned());
        Ok(())
    }

    fn write_result(
        &self,
        repo: &Repo,
        reports: &[StepReport],
        _tools: &ToolEnv,
    ) -> Result<(Outcome, PathBuf)> {
        let worst = flows::worst(reports);
        let result = FpgaResult {
            schema: RESULT_SCHEMA.to_owned(),
            dut: self.design.clone(),
            board: self.board.clone(),
            produced_by: format!("doris {}", env!("CARGO_PKG_VERSION")),
            tags: self.attrs.tags.clone(),
            revision: flows::git_revision(&repo.root),
            timestamp: flows::timestamp(),
            job: self.id.clone(),
            until: self.until.clone(),
            outcome: worst.label().to_owned(),
            message: worst.message().map(str::to_owned),
            snapshot: remote::snapshot(&self.work, reports),
            steps: step_results(reports),
        };
        fs::create_dir_all(&self.work)?;
        let path = self.work.join("result.json");
        crate::tree::write_atomic(&path, serde_json::to_string_pretty(&result)? + "\n")?;
        Ok((worst, path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn config(command: &[&str]) -> FpgaConfig {
        FpgaConfig {
            schema: SCHEMA.to_owned(),
            board: "cw340".to_owned(),
            command: command.iter().map(|s| s.to_string()).collect(),
            remote: None,
            resources: Resources::new(),
            tags: Vec::new(),
        }
    }

    /// `argv` filled in as a local run's command is.
    fn command(argv: &[&str], root: &Path, results: &Path) -> Invocation {
        let cfg = config(argv);
        let values = [("board", "cw340"), ("results", &results.to_string_lossy())];
        invocation(&cfg.command, &values, root, results)
    }

    #[test]
    fn the_command_has_its_placeholders_filled_and_runs_from_the_root() {
        let argv = ["ci/run.sh", "--board={board}", "{results}"];
        let inv = command(&argv, Path::new("/repo"), Path::new("/repo/scratch/r"));
        assert_eq!(inv.program, Path::new("/repo/ci/run.sh"));
        let args: Vec<_> = inv
            .args
            .iter()
            .map(|a| match a {
                Arg::Lit(s) => s.to_string_lossy().into_owned(),
                _ => panic!("only literal arguments"),
            })
            .collect();
        assert_eq!(args, ["--board=cw340", "/repo/scratch/r"]);
        assert_eq!(inv.cwd.as_deref(), Some(Path::new("/repo")));
        assert!(matches!(&inv.stage[..], [Stage::Mkdir(d)] if d == Path::new("/repo/scratch/r")));
        assert_eq!(inv.prechecks, [Precheck::File("/repo/ci/run.sh".into())]);

        // A program by name is looked for on `PATH`, as it is.
        let inv = command(&["bazel", "test"], Path::new("/repo"), Path::new("/r"));
        assert_eq!(inv.program, Path::new("bazel"));
        assert!(inv.prechecks.is_empty());
    }

    #[test]
    fn a_config_needs_a_board_a_command_and_known_placeholders() {
        assert!(
            config(&["run.sh", "{board}", "{results}"])
                .validate(None)
                .is_ok()
        );
        let e = config(&[]).validate(None).unwrap_err();
        assert!(e.to_string().contains("command: give a program"), "{e}");
        let e = config(&["run.sh", "{bord}"]).validate(None).unwrap_err();
        assert!(
            e.to_string().contains("`{bord}` is not a placeholder"),
            "{e}"
        );
        let mut bad = config(&["run.sh"]);
        bad.board = "cw 340".to_owned();
        let e = bad.validate(None).unwrap_err();
        assert!(e.to_string().contains("board"), "{e}");
    }
}
