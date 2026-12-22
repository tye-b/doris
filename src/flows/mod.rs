// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Flows own the shape of the work: which steps exist and how they connect.

pub mod crossing;
pub mod fpga;
pub mod lint;
pub mod testrig;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::config::{Resources, RoleTools, StepResources};
use crate::exec::{self, StepReport};
use crate::repo::{Design, Repo, Scope};
use crate::report::Links;
use crate::select::Attrs;
use crate::step::{Action, DISK, MEMORY, Outcome, Step, Threads};
use crate::tools::{Capability, ToolEnv};

/// One thing a flow needs a tool for, and the capability the tool must
/// have. A flow's first role is its main one: its tool is in the job's ID.
pub struct Role {
    pub name: &'static str,
    pub capability: Capability,
    /// A job can be planned with no tool bound to the role: the flow picks
    /// one that suits the job's other tools, or does without.
    pub optional: bool,
}

/// One tool bound to each of a flow's roles: the tools of one job.
#[derive(Clone, Debug)]
pub struct Bindings {
    /// Role name and tool name, in the order of the flow's roles.
    tools: Vec<(&'static str, String)>,
    label: String,
}

impl Bindings {
    /// The tool bound to `role`, if one is.
    pub fn get(&self, role: &str) -> Option<&str> {
        self.tools
            .iter()
            .find(|(r, _)| *r == role)
            .map(|(_, tool)| tool.as_str())
    }

    /// The tool bound to `role`, which is not optional.
    pub fn tool(&self, role: &str) -> Result<&str> {
        self.get(role)
            .with_context(|| format!("no tool is bound to role `{role}`"))
    }

    /// What follows `@` in the job's ID: the main role's tool, then, after
    /// a `+` each, the tool of every other role config binds several to.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Each role and its tool, in the flow's order.
    pub fn roles(&self) -> Vec<(String, String)> {
        self.tools
            .iter()
            .map(|(r, t)| ((*r).to_owned(), t.clone()))
            .collect()
    }
}

/// The attributes a job of `design` in `flow` has, for filters: run in
/// `context`, with `tools` by role, and tagged with the design file's tags
/// and the flow config's `tags`.
pub fn attrs(
    flow: &str,
    design: &Design,
    context: Option<&Design>,
    tools: Vec<(String, String)>,
    tags: &[String],
) -> Attrs {
    let (scope, top) = match &design.scope {
        Scope::Top => ("top", Some(design.name.clone())),
        Scope::TopIp(top) => ("top-ip", Some(top.clone())),
        Scope::Shared => ("shared", context.map(|t| t.name.clone())),
    };
    Attrs {
        flow: flow.to_owned(),
        design: design.qualified(),
        name: crate::tops::job_design(context.filter(|_| design.scope == Scope::Shared), design),
        top,
        scope: scope.to_owned(),
        tools,
        tags: crate::select::merge_tags(&design.tags, tags),
    }
}

/// A flow owns the step graph of a job and asks capabilities for the
/// tool-specific parts. A value of the flow holds what one run asks of it,
/// such as TestRIG's seed.
pub trait Flow {
    type Config: DeserializeOwned;
    type Job: Job;
    /// The name the command line and the project file's `tool` table use.
    fn name(&self) -> &'static str;
    /// What the flow needs tools for, the main role first.
    fn roles(&self) -> &'static [Role];
    /// Whether a design's jobs use `role` at all. The tools bound to a role
    /// they don't use give no jobs of their own.
    fn uses(&self, _role: &Role, _cfg: &Self::Config) -> bool {
        true
    }
    /// The job of `design` with `tools` bound to the flow's roles.
    fn plan(
        &self,
        repo: &Repo,
        design: &Design,
        cfg: &Self::Config,
        tools: &Bindings,
    ) -> Result<Self::Job>;
}

/// The tools bound to each of `roles`: what the flow config's `tool` table
/// names, and for a role it leaves out, what the project file's does. Every
/// name is checked against the role's capability. A role that is not
/// optional must have a tool.
pub fn bound<'a>(
    flow: &str,
    roles: &'a [Role],
    table: &RoleTools,
    defaults: Option<&RoleTools>,
) -> Result<Vec<(&'a Role, Vec<String>)>> {
    let names: Vec<&str> = roles.iter().map(|r| r.name).collect();
    for (table, key) in [(Some(table), "tool".to_owned())]
        .into_iter()
        .chain([(defaults, format!("the project file's tool.{flow}"))])
    {
        if let Some(unknown) = table
            .into_iter()
            .flat_map(|t| t.keys())
            .find(|role| !names.contains(&role.as_str()))
        {
            bail!(
                "{key}.{unknown}: the {flow} flow has no role `{unknown}`; its roles are: {}",
                names.join(", ")
            );
        }
    }
    roles
        .iter()
        .map(|role| {
            let (tools, key) = match (
                table.get(role.name),
                defaults.and_then(|d| d.get(role.name)),
            ) {
                (Some(names), _) => (names.list(), format!("tool.{}", role.name)),
                (None, Some(names)) => (
                    names.list(),
                    format!("the project file's tool.{flow}.{}", role.name),
                ),
                (None, None) => (Vec::new(), String::new()),
            };
            for (i, name) in tools.iter().enumerate() {
                role.capability.check(name).with_context(|| key.clone())?;
                if tools[..i].contains(name) {
                    bail!("{key}: {} `{name}` is named twice", role.capability.label());
                }
            }
            if tools.is_empty() && !role.optional {
                let known = role.capability.tools()?;
                bail!(
                    "no {what} for role `{role}`: set `tool.{role}`, such as `{role}: {example}`, \
                     or `tool.{flow}.{role}` in the project file",
                    what = role.capability.label(),
                    role = role.name,
                    example = known.first().map_or("TOOL", String::as_str)
                );
            }
            Ok((role, tools.into_iter().map(str::to_owned).collect()))
        })
        .collect()
}

/// An error if a project file's `tool.<flow>` table names a role the flow
/// has not, or a tool the role can't have. It need not name every role.
pub fn check_defaults(flow: &str, roles: &[Role], table: &RoleTools) -> Result<()> {
    let relaxed: Vec<Role> = roles
        .iter()
        .map(|r| Role {
            name: r.name,
            capability: r.capability,
            optional: true,
        })
        .collect();
    bound(flow, &relaxed, &RoleTools::new(), Some(table)).map(|_| ())
}

/// Every way to bind one tool to each role, given the tools `bound` found:
/// one job each. Several tools for a role give a job per tool. The main
/// role's tools vary slowest, so its order is the order of the jobs.
pub fn all_bindings(bound: &[(&Role, Vec<String>)]) -> Vec<Bindings> {
    let mut all: Vec<Vec<(&'static str, String)>> = vec![Vec::new()];
    for (role, tools) in bound {
        if tools.is_empty() {
            continue;
        }
        all = all
            .into_iter()
            .flat_map(|chosen| {
                tools.iter().map(move |tool| {
                    let mut chosen = chosen.clone();
                    chosen.push((role.name, tool.clone()));
                    chosen
                })
            })
            .collect();
    }
    // A role with one tool says nothing about which job this is.
    let several: Vec<&str> = bound
        .iter()
        .skip(1)
        .filter(|(_, tools)| tools.len() > 1)
        .map(|(role, _)| role.name)
        .collect();
    all.into_iter()
        .map(|tools| {
            let label: Vec<&str> = tools
                .iter()
                .enumerate()
                .filter(|(i, (role, _))| *i == 0 || several.contains(role))
                .map(|(_, (_, tool))| tool.as_str())
                .collect();
            Bindings {
                label: label.join("+"),
                tools,
            }
        })
        .collect()
}

/// The jobs of `design` in `flow`: one for each way its config, and the
/// project file's defaults, bind a tool to each role.
pub fn plan_jobs<F: Flow>(
    flow: &F,
    repo: &Repo,
    design: &Design,
    cfg: &F::Config,
    table: &RoleTools,
) -> Result<Vec<F::Job>> {
    let mut bound = bound(
        flow.name(),
        flow.roles(),
        table,
        repo.tool_defaults.get(flow.name()),
    )?;
    bound.retain(|(role, _)| flow.uses(role, cfg));
    all_bindings(&bound)
        .iter()
        .map(|b| flow.plan(repo, design, cfg, b))
        .collect()
}

/// The version of each tool `steps` use, by the tool's name, as its probe
/// reports it. A tool whose probe fails is left out.
pub fn tool_versions(steps: &[Step], env: &ToolEnv) -> BTreeMap<String, String> {
    steps
        .iter()
        .flat_map(Step::leaves)
        .flat_map(Step::invocations)
        .flat_map(|inv| &inv.tools)
        .filter_map(|tool| {
            let version = tool.0.probe(&env.for_tool(tool.0.name())).ok()?;
            Some((tool.0.name().to_owned(), version.0))
        })
        .collect()
}

/// One design in one flow, with one tool bound to each of the flow's roles:
/// what `doris run` runs and writes a result file for.
pub trait Job {
    /// `FLOW/DESIGN@TOOL`.
    fn id(&self) -> &str;
    fn design(&self) -> &str;
    /// What filters match the job on.
    fn attrs(&self) -> &Attrs;
    /// The flow config file the job was planned from: the file whose
    /// `resources` its steps hold.
    fn config(&self) -> &std::path::Path;
    /// The job's directory, which holds its steps' directories.
    fn work_dir(&self) -> &std::path::Path;
    fn steps(&self) -> &[Step];
    /// Cut the job short: keep only `step` and the steps it depends on.
    fn stop_after(&mut self, step: &str) -> Result<()>;
    /// Write the job's result file and return the job's outcome, the worst
    /// of its steps, and where the file is.
    /// `tools` answers for the versions of the job's tools.
    fn write_result(
        &self,
        repo: &Repo,
        reports: &[StepReport],
        tools: &ToolEnv,
    ) -> Result<(Outcome, PathBuf)>;
    /// What a person needs to run the job again as it ran, printed with its
    /// outcome, such as a seed.
    fn note(&self) -> Option<String> {
        None
    }
}

/// The steps of a job cut short at `until`.
pub fn prune(steps: &mut Vec<Step>, until: &str) -> Result<()> {
    *steps = exec::prune_until(std::mem::take(steps), until)?;
    Ok(())
}

/// Give each step what the flow's config says it holds from the resource
/// pools. A key names a part of a step: `STEP`, its command, or
/// `STEP.SERVICE`, one of its services. `PART@TOOL` gives a part's values
/// for one tool alone, the tool the part runs, and wins where both set a
/// value. What a step holds is the sum of what its parts hold, and its disk,
/// which only `STEP` and `STEP@TOOL` set: a step's parts share its
/// directory.
///
/// A step or service that is not one of the job's is an error: steps the
/// job doesn't have, such as another simulator's, are named in `known`. So
/// is a tool that is none of `tools`, every tool doris knows of, nor one the
/// job's steps run.
pub fn apply_resources(
    steps: &mut [Step],
    resources: &Resources,
    known: &[&str],
    tools: &[String],
) -> Result<()> {
    for (name, r) in resources {
        let (part, for_tool) = split_tool(name);
        let runs = |t: &str| {
            steps
                .iter()
                .any(|s| s.parts().iter().any(|(_, inv)| inv.tool_name() == Some(t)))
        };
        if let Some(t) = for_tool.filter(|t| !tools.iter().any(|k| k == t) && !runs(t)) {
            bail!(
                "resources.{name}: no tool is named `{t}`; the tools are: {}",
                tools.join(", ")
            );
        }
        let (step, service) = split_part(steps, known, part);
        let Some(s) = steps.iter().find(|s| s.name == step) else {
            if known.contains(&step) {
                continue;
            }
            let names: Vec<&str> = steps.iter().map(|s| s.name.as_str()).collect();
            bail!(
                "resources: no step named `{step}`; steps are: {}",
                names.join(", ")
            );
        };
        if let Some(svc) = service {
            if !s.services.iter().any(|x| x.name == svc) {
                let names: Vec<&str> = s.services.iter().map(|x| x.name.as_str()).collect();
                bail!(
                    "resources.{name}: step `{step}` has no service named `{svc}`; its services are: {}",
                    match names.is_empty() {
                        true => "none".to_owned(),
                        false => names.join(", "),
                    }
                );
            }
            if r.disk.is_some() {
                bail!(
                    "resources.{name}.disk: a step's services share its directory, so its disk is the step's; give it under `{step}`"
                );
            }
        }
    }
    for step in steps.iter_mut() {
        let name = step.name.clone();
        let cmd_tool = match &step.action {
            Action::Exec(inv) => inv.tool_name().map(str::to_owned),
            _ => None,
        };
        let r = held(resources, &name, cmd_tool.as_deref());
        if let Some(bytes) = r.disk {
            step.holds.insert(DISK.to_owned(), bytes);
        }
        let Action::Exec(inv) = &mut step.action else {
            // A step with no command of its own holds the memory itself.
            if let Some(bytes) = r.memory {
                step.holds.insert(MEMORY.to_owned(), bytes);
            }
            continue;
        };
        give(inv, &r, &name)?;
        for svc in &mut step.services {
            let key = format!("{name}.{}", svc.name);
            let r = held(resources, &key, svc.invocation.tool_name());
            give(&mut svc.invocation, &r, &key)?;
        }
    }
    Ok(())
}

/// Give one part of a step, run by `inv`, its threads and memory.
fn give(inv: &mut crate::step::Invocation, r: &StepResources, key: &str) -> Result<()> {
    if let Some(n) = r.threads {
        if n == 0 {
            bail!("resources.{key}.threads: a step has at least 1 thread");
        }
        inv.threads = Threads::Count(n);
    }
    if let Some(bytes) = r.memory {
        inv.resources.retain(|(pool, _)| pool != MEMORY);
        inv.resources.push((MEMORY.to_owned(), bytes));
    }
    Ok(())
}

/// A `resources` key as the part it names and the tool, if it names one.
pub fn split_tool(key: &str) -> (&str, Option<&str>) {
    match key.split_once('@') {
        Some((part, tool)) => (part, Some(tool)),
        None => (key, None),
    }
}

/// A part's name as the step and the service, if it names one. A step's
/// own name may have a `.` in it, so a name that is a step's is that step.
fn split_part<'a>(steps: &[Step], known: &[&str], part: &'a str) -> (&'a str, Option<&'a str>) {
    let is_step = |n: &str| steps.iter().any(|s| s.name == n) || known.contains(&n);
    match part.rsplit_once('.') {
        Some((step, svc)) if !is_step(part) && is_step(step) => (step, Some(svc)),
        _ => (part, None),
    }
}

/// What a flow config's `resources` gives one part of a step, named `key`
/// as `STEP` or `STEP.SERVICE`, that runs `tool`: each value from
/// `KEY@TOOL` if it sets it, else from `KEY`.
pub fn held(resources: &Resources, key: &str, tool: Option<&str>) -> StepResources {
    let all = resources.get(key);
    let own = tool.and_then(|t| resources.get(&format!("{key}@{t}")));
    let pick = |f: fn(&StepResources) -> Option<u64>| own.and_then(f).or_else(|| all.and_then(f));
    StepResources {
        threads: own
            .and_then(|r| r.threads)
            .or_else(|| all.and_then(|r| r.threads)),
        memory: pick(|r| r.memory),
        disk: pick(|r| r.disk),
    }
}

/// A step as a result file records it.
#[derive(Serialize, Deserialize)]
pub struct StepResult {
    pub name: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub seconds: f64,
    /// The step's cache key, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Whether the outcome came from the cache, without running the step.
    pub cached: bool,
    /// What the scheduler measured. Not there for a step that was skipped,
    /// or in a result written before doris measured steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<StepMetrics>,
    /// How each child of a cache unit ended, in the order they ended: a
    /// unit is one step to the rest of the job, and these say what it did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<ChildResult>,
}

/// A child of a cache unit, as a result file records it.
#[derive(Serialize, Deserialize)]
pub struct ChildResult {
    pub name: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub seconds: f64,
    /// Done in an earlier run that was interrupted, and not run again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resumed: bool,
}

/// What the scheduler measured of one step, as a result file records it.
/// Times are in seconds.
#[derive(Clone, Serialize, Deserialize)]
pub struct StepMetrics {
    /// When the step started and ended, from the start of the run.
    pub started: f64,
    pub ended: f64,
    /// How long it was ready to go but held back by `-j` or a resource pool.
    pub waited: f64,
    /// How long it took to work out its key and look for that in the
    /// cache, before it started. Part of `seconds`.
    #[serde(default)]
    pub key_seconds: f64,
    /// The CPU time, user and system, of its command and services and what
    /// they started. Not there for a cached or in-process step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_seconds: Option<f64>,
    /// The most memory any one of its processes had resident.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rss_bytes: Option<u64>,
    /// The rest is there only for a step measured in a cgroup of its own,
    /// which accounts for all its processes at once. The most memory they
    /// had at once, page cache included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_peak_bytes: Option<u64>,
    /// How many CPUs it kept busy: on average, and in its busiest seconds,
    /// the 95th percentile of each second's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallelism: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallelism_p95: Option<f64>,
    /// The most its working directory took on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_peak_bytes: Option<u64>,
    /// What it held from each resource pool while it ran.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resources: BTreeMap<String, u64>,
    /// The tool its command runs, if it runs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// For a step with services, each part of it: its command, then each
    /// service. Each was measured in a cgroup of its own, under the step's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<PartMetrics>,
}

/// One part of a step with services, as a result file records it.
#[derive(Clone, Serialize, Deserialize)]
pub struct PartMetrics {
    /// The service's name. Not there for the step's command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// What it held: its threads and the pools its process names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resources: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_peak_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallelism: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallelism_p95: Option<f64>,
    /// Whether the kernel killed a process of it for going over the
    /// memory the step holds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub killed_for_memory: bool,
}

/// A ratio to two places, so a file does not carry noise.
fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

pub fn step_results(reports: &[StepReport]) -> Vec<StepResult> {
    reports
        .iter()
        .map(|r| StepResult {
            name: r.name.clone(),
            outcome: r.outcome.label().to_owned(),
            message: r.outcome.message().map(str::to_owned),
            seconds: r.elapsed.as_secs_f64(),
            key: r.key.clone(),
            cached: r.cached,
            metrics: r.timing.as_ref().map(|t| {
                let m = t.measured.as_ref();
                StepMetrics {
                    started: t.started.as_secs_f64(),
                    ended: t.ended.as_secs_f64(),
                    waited: t.waited.as_secs_f64(),
                    key_seconds: t.looking.as_secs_f64(),
                    // The cgroup's CPU time counts processes that were never
                    // waited for, such as a daemon a tool left behind.
                    cpu_seconds: m
                        .and_then(|m| m.cpu)
                        .or(t.usage.map(|u| u.cpu))
                        .map(|c| c.as_secs_f64()),
                    max_rss_bytes: t.usage.map(|u| u.max_rss),
                    memory_peak_bytes: m.and_then(|m| m.memory_peak),
                    parallelism: m.and_then(|m| m.parallelism).map(round2),
                    parallelism_p95: m.and_then(|m| m.parallelism_p95).map(round2),
                    disk_peak_bytes: m.map(|m| m.disk_peak),
                    resources: t.resources.clone(),
                    tool: t.parts.first().and_then(|p| p.tool.clone()),
                    parts: match t.parts.len() > 1 {
                        true => t.parts.iter().map(part_metrics).collect(),
                        false => Vec::new(),
                    },
                }
            }),
            children: r
                .children
                .iter()
                .map(|c| ChildResult {
                    name: c.name.clone(),
                    outcome: c.outcome.label().to_owned(),
                    message: c.outcome.message().map(str::to_owned),
                    seconds: c.elapsed.as_secs_f64(),
                    resumed: c.resumed,
                })
                .collect(),
        })
        .collect()
}

fn part_metrics(p: &crate::exec::Part) -> PartMetrics {
    let m = p.measured.as_ref();
    PartMetrics {
        service: p.service.clone(),
        tool: p.tool.clone(),
        resources: p.held.clone(),
        cpu_seconds: m.and_then(|m| m.cpu).map(|c| c.as_secs_f64()),
        memory_peak_bytes: m.and_then(|m| m.memory_peak),
        parallelism: m.and_then(|m| m.parallelism).map(round2),
        parallelism_p95: m.and_then(|m| m.parallelism_p95).map(round2),
        killed_for_memory: m.is_some_and(|m| m.killed_for_memory),
    }
}

/// A job's outcome: the worst of its steps.
pub fn worst(reports: &[StepReport]) -> Outcome {
    reports
        .iter()
        .map(|r| &r.outcome)
        .max_by_key(|o| o.severity())
        .cloned()
        .unwrap_or(Outcome::Passed)
}

/// The time now, as result files write it.
pub fn timestamp() -> String {
    humantime::format_rfc3339_seconds(std::time::SystemTime::now()).to_string()
}

/// The commit, with ` (dirty)` if the tree has changes.
pub fn git_revision(root: &Path) -> Option<String> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    };
    let rev = git(&["rev-parse", "HEAD"])?;
    let dirty =
        git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    Some(if dirty { format!("{rev} (dirty)") } else { rev })
}

/// A result file of any flow this doris can report on.
pub enum JobResult {
    Testrig(testrig::TestrigResult),
    Lint(lint::LintResult),
    /// CDC or RDC, as its schema says.
    Crossing(crossing::CrossingResult),
    Fpga(fpga::FpgaResult),
}

impl JobResult {
    /// A result file's content, as the flow its `schema` names.
    pub fn parse(json: &[u8]) -> Result<JobResult> {
        #[derive(Deserialize)]
        struct Header {
            schema: String,
        }
        let header: Header = serde_json::from_slice(json).context("not a result file")?;
        match header.schema.as_str() {
            testrig::RESULT_SCHEMA => Ok(JobResult::Testrig(serde_json::from_slice(json)?)),
            lint::RESULT_SCHEMA => Ok(JobResult::Lint(serde_json::from_slice(json)?)),
            crossing::CDC_RESULT_SCHEMA | crossing::RDC_RESULT_SCHEMA => {
                Ok(JobResult::Crossing(serde_json::from_slice(json)?))
            }
            fpga::RESULT_SCHEMA => Ok(JobResult::Fpga(serde_json::from_slice(json)?)),
            other => bail!(
                "its schema is `{other}`, and this doris reports on `{}`, `{}`, `{}`, `{}` and `{}`",
                testrig::RESULT_SCHEMA,
                lint::RESULT_SCHEMA,
                crossing::CDC_RESULT_SCHEMA,
                crossing::RDC_RESULT_SCHEMA,
                fpga::RESULT_SCHEMA
            ),
        }
    }

    pub fn job(&self) -> &str {
        match self {
            JobResult::Testrig(r) => &r.job,
            JobResult::Lint(r) => &r.job,
            JobResult::Crossing(r) => &r.job,
            JobResult::Fpga(r) => &r.job,
        }
    }

    /// The name of the flow the job is of, as the command line has it.
    pub fn flow(&self) -> &'static str {
        match self {
            JobResult::Testrig(_) => "testrig",
            JobResult::Lint(_) => "lint",
            JobResult::Crossing(r) => r.kind().name(),
            JobResult::Fpga(_) => fpga::NAME,
        }
    }

    pub fn outcome(&self) -> &str {
        match self {
            JobResult::Testrig(r) => &r.outcome,
            JobResult::Lint(r) => &r.outcome,
            JobResult::Crossing(r) => &r.outcome,
            JobResult::Fpga(r) => &r.outcome,
        }
    }

    pub fn steps(&self) -> &[StepResult] {
        match self {
            JobResult::Testrig(r) => &r.steps,
            JobResult::Lint(r) => &r.steps,
            JobResult::Crossing(r) => &r.steps,
            JobResult::Fpga(r) => &r.steps,
        }
    }

    /// The job's page.
    pub fn page(&self, links: &Links) -> String {
        match self {
            JobResult::Testrig(r) => testrig::report::job_page(r, links),
            JobResult::Lint(r) => lint::report::job_page(r, links),
            JobResult::Crossing(r) => crossing::report::job_page(r, links),
            JobResult::Fpga(r) => fpga::report::job_page(r, links),
        }
    }
}

/// The index of one past run's jobs, which are all of one flow. `title` and
/// `about` head it. `None` if there are no results.
pub fn run_index(title: &str, about: &[(&str, String)], results: &[JobResult]) -> Option<String> {
    let testrig: Vec<&testrig::TestrigResult> = results
        .iter()
        .filter_map(|r| match r {
            JobResult::Testrig(r) => Some(r),
            _ => None,
        })
        .collect();
    let lint: Vec<&lint::LintResult> = results
        .iter()
        .filter_map(|r| match r {
            JobResult::Lint(r) => Some(r),
            _ => None,
        })
        .collect();
    let crossing: Vec<&crossing::CrossingResult> = results
        .iter()
        .filter_map(|r| match r {
            JobResult::Crossing(r) => Some(r),
            _ => None,
        })
        .collect();
    let fpga: Vec<&fpga::FpgaResult> = results
        .iter()
        .filter_map(|r| match r {
            JobResult::Fpga(r) => Some(r),
            _ => None,
        })
        .collect();
    if !testrig.is_empty() {
        Some(testrig::report::run_index(title, about, &testrig))
    } else if !lint.is_empty() {
        Some(lint::report::run_index(title, about, &lint))
    } else if !crossing.is_empty() {
        Some(crossing::report::run_index(title, about, &crossing))
    } else if !fpga.is_empty() {
        Some(fpga::report::run_index(title, about, &fpga))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step::Invocation;

    fn design(name: &str, scope: Scope, tags: &[&str]) -> Design {
        Design {
            name: name.to_owned(),
            file: PathBuf::from(format!("{name}/design.hjson")),
            core: None,
            top: None,
            scope,
            mappings: Vec::new(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            testrig: None,
            lint: None,
            cdc: None,
            rdc: None,
            fpga: None,
        }
    }

    #[test]
    fn a_job_has_its_designs_scope_top_tools_and_tags() {
        let top = design("eg", Scope::Top, &["chip"]);
        let own = design("aes", Scope::TopIp("eg".into()), &["slow", "dv"]);
        let shared = design("uart", Scope::Shared, &[]);
        let tools = vec![("linter".to_owned(), "verible".to_owned())];
        let flow_tags = ["dv".to_owned(), "nightly".to_owned()];

        let a = attrs("lint", &top, None, tools.clone(), &[]);
        assert_eq!((a.scope.as_str(), a.top.as_deref()), ("top", Some("eg")));
        assert_eq!(a.tags, ["chip"]);

        // A flow config's tags follow the design file's, each once.
        let a = attrs("lint", &own, Some(&top), tools.clone(), &flow_tags);
        assert_eq!((a.design.as_str(), a.name.as_str()), ("eg/aes", "eg/aes"));
        assert_eq!((a.scope.as_str(), a.top.as_deref()), ("top-ip", Some("eg")));
        assert_eq!(a.tags, ["slow", "dv", "nightly"]);
        assert_eq!(a.values("tool.linter"), ["verible"]);

        // A shared design's top is the one whose context it is run in.
        let a = attrs("lint", &shared, Some(&top), tools.clone(), &[]);
        assert_eq!((a.design.as_str(), a.name.as_str()), ("uart", "eg/uart"));
        assert_eq!((a.scope.as_str(), a.top.as_deref()), ("shared", Some("eg")));
        let a = attrs("lint", &shared, None, tools, &[]);
        assert_eq!(a.top, None);
        assert!(a.values("top").is_empty());
    }

    #[test]
    fn a_config_says_what_a_step_holds() {
        let resources: Resources = serde_json::from_str(
            r#"{"build": {"threads": 4, "memory": "16G", "disk": "1.5G"}, "run": {"memory": "512M"}}"#,
        )
        .unwrap();
        let step = |name: &str| Step::exec(name, "/w".into(), Invocation::new("tool"));
        let mut steps = [step("build"), step("run")];
        apply_resources(&mut steps, &resources, &[], &[]).unwrap();
        let held = |s: &Step| {
            let all: Vec<String> = s
                .resources(16)
                .iter()
                .map(|(pool, n)| format!("{pool}={}", crate::step::amount(pool, *n)))
                .collect();
            all.join(" ")
        };
        assert_eq!(held(&steps[0]), "disk=1.5G memory=16.0G threads=4");
        assert_eq!(held(&steps[1]), "memory=512.0M threads=1");

        // A step of another tool's job is left alone. Any other name is a
        // mistake.
        let mut lint = [step("lint")];
        let e = apply_resources(&mut lint, &resources, &["run"], &[]).unwrap_err();
        assert_eq!(
            e.to_string(),
            "resources: no step named `build`; steps are: lint"
        );
        assert!(serde_json::from_str::<Resources>(r#"{"build": {"memory": "lots"}}"#).is_err());
        assert!(serde_json::from_str::<Resources>(r#"{"build": {"cores": 4}}"#).is_err());
    }

    /// An invocation of `tool`, a program of that name.
    fn running(tool: &str) -> Invocation {
        Invocation::new("tool").tool(crate::tools::program::<&str>(tool, &[]))
    }

    #[test]
    fn a_tool_can_be_given_its_own_values() {
        // slang uses more threads than the others; every linter's lint
        // holds 1G.
        let resources: Resources = serde_json::from_str(
            r#"{"lint": {"threads": 1, "memory": "1G"}, "lint@slang": {"threads": 4}}"#,
        )
        .unwrap();
        let tools = ["slang".to_owned(), "verible".to_owned()];
        let threads = |tool: &str| {
            let mut steps = [Step::exec("lint", "/w".into(), running(tool))];
            apply_resources(&mut steps, &resources, &[], &tools).unwrap();
            let r = steps[0].resources(16);
            (r[crate::step::THREADS], r[MEMORY])
        };
        assert_eq!(threads("slang"), (4, 1 << 30));
        assert_eq!(threads("verible"), (1, 1 << 30));

        // A tool no plugin has is a mistake, as a step no job has is.
        let typo: Resources = serde_json::from_str(r#"{"lint@slnag": {"threads": 4}}"#).unwrap();
        let mut steps = [Step::exec("lint", "/w".into(), running("slang"))];
        let e = apply_resources(&mut steps, &typo, &[], &tools).unwrap_err();
        assert_eq!(
            e.to_string(),
            "resources.lint@slnag: no tool is named `slnag`; the tools are: slang, verible"
        );
    }

    #[test]
    fn each_service_holds_its_own_and_the_step_holds_the_sum() {
        use crate::step::Service;
        let resources: Resources = serde_json::from_str(
            r#"{
                "run": {"memory": "1G", "disk": "2G"},
                "run.dut": {"threads": 2, "memory": "4G"},
                "run.dut@xcelium": {"threads": 8},
                "run.reference@sail": {"memory": "512M"}
            }"#,
        )
        .unwrap();
        let tools = [
            "xcelium".to_owned(),
            "verilator".to_owned(),
            "sail".to_owned(),
        ];
        let step = |sim: &str| {
            Step::exec("run", "/w".into(), Invocation::new("engine"))
                .service(Service::new("reference", "ref", running("sail")))
                .service(Service::new("dut", "dut", running(sim)))
        };
        let held = |sim: &str| {
            let mut steps = [step(sim)];
            apply_resources(&mut steps, &resources, &[], &tools).unwrap();
            let r = steps[0].resources(16);
            (r[crate::step::THREADS], r[MEMORY] >> 20, r[DISK] >> 30)
        };
        // The engine's 1 thread and 1G, the reference model's 1 and 512M,
        // and the simulator's own.
        assert_eq!(held("xcelium"), (1 + 1 + 8, 1024 + 512 + 4096, 2));
        assert_eq!(held("verilator"), (1 + 1 + 2, 1024 + 512 + 4096, 2));

        let fails = |json: &str| {
            let r: Resources = serde_json::from_str(json).unwrap();
            let mut steps = [step("xcelium")];
            apply_resources(&mut steps, &r, &[], &tools)
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            fails(r#"{"run.sut": {"threads": 2}}"#),
            "resources.run.sut: step `run` has no service named `sut`; its services are: reference, dut"
        );
        assert_eq!(
            fails(r#"{"run.dut": {"disk": "1G"}}"#),
            "resources.run.dut.disk: a step's services share its directory, so its disk is the step's; give it under `run`"
        );
    }
}
