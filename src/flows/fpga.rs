// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! FPGA: a design's tests on an FPGA board, run from the working tree
//! through a backend a site supplies. See the book's "FPGA" chapter.

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{Resources, RoleTools};
use crate::exec::StepReport;
use crate::flows::{self, Bindings, Role, StepResult, step_results};
use crate::repo::{Design, Repo};
use crate::step::{Action, Outcome, Precheck, Step};
use crate::tools::ToolEnv;
use crate::tops;

pub mod report;
mod snapshot;

pub use snapshot::Snapshot;

pub const SCHEMA: &str = "dv/fpga/1";

pub const RESULT_SCHEMA: &str = "dv/fpga-result/1";

/// The flow's name, on the command line and in the project file's `tool`.
pub const NAME: &str = "fpga";

/// The flow binds no tools: the tests run wherever a site's backend runs
/// them.
pub const ROLES: &[Role] = &[];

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
    /// A commit whoever runs the tests has without the developer's changes,
    /// such as `upstream/main`. The snapshot holds what the working tree
    /// has that the merge-base of this and `HEAD` has not.
    pub base: String,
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
        if self.base.trim().is_empty() {
            bail!("base: name a commit, such as `upstream/main`");
        }
        Ok(())
    }
}

/// The FPGA flow.
pub struct Fpga;

const SNAPSHOT_STEP: &str = "snapshot";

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

    // snapshot: the working tree, as a bundle against the base. It is
    // volatile, because what it reads is the whole working tree.
    let dir = work.join(SNAPSHOT_STEP);
    let (root, base, exclude) = (repo.root.clone(), cfg.base.clone(), repo.work_dir());
    let take = move |dir: &std::path::Path| -> Result<()> {
        snapshot::take(&root, &base, &exclude, dir).map(|_| ())
    };
    let mut snapshot = Step::with_action(
        SNAPSHOT_STEP,
        dir.clone(),
        Action::InProcess(Box::new(take)),
    )
    .output("bundle", dir.join(snapshot::BUNDLE_FILE))
    .output("snapshot", dir.join(snapshot::SNAPSHOT_FILE))
    .precheck(Precheck::Program("git".into()));
    snapshot.volatile = true;

    let mut steps = vec![snapshot];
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
    /// What was run: the working tree as a commit. Not there if the snapshot
    /// step did not pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Snapshot>,
    pub steps: Vec<StepResult>,
}

impl Job {
    /// The snapshot, if the snapshot step passed in this job.
    fn snapshot(&self, reports: &[StepReport]) -> Option<Snapshot> {
        let passed = reports
            .iter()
            .any(|r| r.name == SNAPSHOT_STEP && r.outcome == Outcome::Passed);
        if !passed {
            return None;
        }
        let file = self.work.join(SNAPSHOT_STEP).join(snapshot::SNAPSHOT_FILE);
        serde_json::from_slice(&fs::read(file).ok()?).ok()
    }
}

impl flows::Job for Job {
    fn id(&self) -> &str {
        &self.id
    }

    fn attrs(&self) -> &crate::select::Attrs {
        &self.attrs
    }

    fn work_dir(&self) -> &std::path::Path {
        &self.work
    }

    fn design(&self) -> &str {
        &self.design
    }

    fn config(&self) -> &std::path::Path {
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
            snapshot: self.snapshot(reports),
            steps: step_results(reports),
        };
        fs::create_dir_all(&self.work)?;
        let path = self.work.join("result.json");
        crate::tree::write_atomic(&path, serde_json::to_string_pretty(&result)? + "\n")?;
        Ok((worst, path))
    }
}
