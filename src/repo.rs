// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! Repository discovery: find the project file, then the design files and
//! flow config files it points at.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use crate::config::{
    self, DESIGN_SCHEMA, DesignFile, PROJECT_SCHEMA, ProjectFile, RoleTools, ScopeKey,
};
use crate::flows;
use crate::flows::crossing::{self, CrossingConfig};
use crate::flows::fpga::{self, FpgaConfig};
use crate::flows::lint::{self, LintConfig};
use crate::flows::testrig::{self, TestrigConfig};
use crate::tools::Crossing;

/// The project file's stem. The name is deliberately not doris-specific; a
/// file of this name is only a project file if its schema says so.
pub const PROJECT_STEM: &str = "project";

/// The design file's stem. There is one per design directory, and flow config
/// files at or below that directory belong to it.
pub const DESIGN_STEM: &str = "design";

pub struct Repo {
    pub root: PathBuf,
    pub cores_root: Vec<PathBuf>,
    pub designs: Vec<Design>,
    /// The project file's `tool`: the tools of each flow's roles, by flow
    /// name, where a flow config binds none.
    pub tool_defaults: BTreeMap<String, RoleTools>,
    /// The project file's named filter sets, used as `@NAME`.
    pub filter_sets: BTreeMap<String, crate::select::Filters>,
}

/// A design and the flows configured for it, one config file per flow.
pub struct Design {
    pub name: String,
    /// The design file.
    pub file: PathBuf,
    /// The RTL core and top module. Lint checks them; TestRIG simulates its
    /// own testbench core.
    pub core: Option<String>,
    pub top: Option<String>,
    pub scope: Scope,
    /// FuseSoC mappings for every flow that resolves `core`. A top's also
    /// apply to each design run in its context.
    pub mappings: Vec<String>,
    /// The design file's tags, which every job of the design has. A flow
    /// config's own are in its `config.tags`.
    pub tags: Vec<String>,
    pub testrig: Option<FlowConfig<TestrigConfig>>,
    pub lint: Option<FlowConfig<LintConfig>>,
    pub cdc: Option<FlowConfig<CrossingConfig>>,
    pub rdc: Option<FlowConfig<CrossingConfig>>,
    pub fpga: Option<FlowConfig<FpgaConfig>>,
}

/// Where a design sits among the project's tops.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Not a top's own: any top may use it.
    Shared,
    /// A top: a design that others are run in the context of.
    Top,
    /// A top's own design, with the top's name. Its design file is below the
    /// top's directory.
    TopIp(String),
}

impl Scope {
    /// The name `doris flows` shows.
    pub fn label(&self) -> &str {
        match self {
            Scope::Shared => "shared",
            Scope::Top => "top",
            Scope::TopIp(top) => top,
        }
    }
}

impl Design {
    /// The name that is unique in the project: `TOP/NAME` for a top's own
    /// design, and the plain name otherwise.
    pub fn qualified(&self) -> String {
        match &self.scope {
            Scope::TopIp(top) => format!("{top}/{}", self.name),
            _ => self.name.clone(),
        }
    }

    pub fn is_top(&self) -> bool {
        self.scope == Scope::Top
    }
}

/// A design a command line selects, and the top it asks for the design to
/// be run in the context of, if it names one for a shared design.
pub struct Selected<'a> {
    pub design: &'a Design,
    pub context: Option<&'a Design>,
}

pub struct FlowConfig<T> {
    pub file: PathBuf,
    pub config: T,
}

/// What loading a repo's config found. Loading carries on past a bad file,
/// so every problem is reported at once.
/// Messages hold absolute paths; see `Ui` for how they are shown.
pub struct Diagnostics {
    /// The repo root: the project file's directory.
    pub root: PathBuf,
    /// Every config file read, in the order read.
    pub checked: Vec<PathBuf>,
    pub errors: Vec<anyhow::Error>,
    pub warnings: Vec<String>,
}

impl Diagnostics {
    fn checked(&mut self, file: &Path) {
        if !self.checked.iter().any(|f| f == file) {
            self.checked.push(file.to_owned());
        }
    }
}

impl Repo {
    /// Walk up from `start` to the first directory holding a project file
    /// with the project schema, and load every config file it leads to,
    /// collecting problems instead of stopping at the first. Fails only if
    /// there is no project file. The repo is `None` if the project file
    /// itself doesn't load; it should not be used if there are errors.
    ///
    /// `project` is the project file to load instead, if one is given.
    pub fn discover(start: &Path, project: Option<&Path>) -> Result<(Option<Repo>, Diagnostics)> {
        let Location { root, file } = locate(start, project)?;
        let mut diag = Diagnostics {
            root: root.clone(),
            checked: Vec::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
        };
        let repo = Repo::load(&root, &file, &mut diag);
        Ok((repo, diag))
    }

    fn load(root: &Path, file: &Path, diag: &mut Diagnostics) -> Option<Repo> {
        diag.checked(file);
        let project: ProjectFile = match config::load(file, PROJECT_SCHEMA) {
            Ok(p) => p,
            Err(e) => {
                diag.errors.push(e);
                return None;
            }
        };
        let mut files: BTreeSet<PathBuf> = BTreeSet::new();
        for pattern in &project.configs {
            if let Err(e) = expand(root, pattern, &mut files, diag) {
                diag.errors.push(e);
            }
        }

        // The defaults are checked on their own, so a mistake in one is
        // reported once, against the project file, not by every flow config.
        let mut tool_defaults = BTreeMap::new();
        for (flow, table) in project.tool {
            let roles = match flow.as_str() {
                testrig::NAME => testrig::ROLES,
                lint::NAME => lint::ROLES,
                "cdc" => Crossing::Cdc.roles(),
                "rdc" => Crossing::Rdc.roles(),
                fpga::NAME => fpga::ROLES,
                _ => {
                    diag.errors.push(anyhow!(
                        "{}: tool.{flow}: no flow is named `{flow}`; the flows are: {}, {}, cdc, rdc, {}",
                        file.display(),
                        testrig::NAME,
                        lint::NAME,
                        fpga::NAME
                    ));
                    continue;
                }
            };
            match flows::check_defaults(&flow, roles, &table) {
                Ok(()) => {
                    tool_defaults.insert(flow, table);
                }
                Err(e) => diag.errors.push(e.context(file.display().to_string())),
            }
        }

        let mut filter_sets = BTreeMap::new();
        for (name, set) in &project.filters {
            let ok = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
            if !ok {
                diag.errors.push(anyhow!(
                    "{}: filters.{name}: a filter set's name is made of letters, digits, `_` and `-`",
                    file.display()
                ));
                continue;
            }
            match set.parse() {
                Ok(filters) => {
                    filter_sets.insert(name.clone(), filters);
                }
                Err(e) => diag
                    .errors
                    .push(e.context(format!("{}: filters.{name}", file.display()))),
            }
        }

        let mut loader = Loader {
            root,
            designs: BTreeMap::new(),
            kept_shared: BTreeSet::new(),
            tool_defaults: &tool_defaults,
            diag,
        };
        for file in files {
            loader.diag.checked(&file);
            if let Err(e) = loader.config_file(&file) {
                loader.diag.errors.push(e);
            }
        }

        let kept_shared = loader.kept_shared;
        let mut designs: Vec<Design> = loader.designs.into_values().flatten().collect();
        set_scopes(&mut designs, &kept_shared, diag);

        let mut by_name: BTreeMap<String, Design> = BTreeMap::new();
        for design in designs {
            if design.name.contains(['/', '@', '#']) {
                diag.errors.push(anyhow!(
                    "{}: the name `{}` has a `/`, `@` or `#`, which job IDs use",
                    design.file.display(),
                    design.name
                ));
                continue;
            }
            let name = design.qualified();
            if let Some(prev) = by_name.get(&name) {
                diag.errors.push(anyhow!(
                    "two designs are named `{name}`: {} and {}",
                    prev.file.display(),
                    design.file.display()
                ));
                continue;
            }
            by_name.insert(name, design);
        }
        // `TOP/NAME` is also how a shared design is named in a top's
        // context, so a top's own design can't take a shared design's name.
        for design in by_name.values() {
            if let (Scope::TopIp(_), Some(shared)) = (&design.scope, by_name.get(&design.name)) {
                diag.errors.push(anyhow!(
                    "`{}` has the name of the {} design `{}`: {} and {}",
                    design.qualified(),
                    shared.scope.label(),
                    shared.name,
                    design.file.display(),
                    shared.file.display()
                ));
            }
        }
        Some(Repo {
            root: root.to_owned(),
            cores_root: project.cores_root.iter().map(|p| root.join(p)).collect(),
            designs: by_name.into_values().collect(),
            tool_defaults,
            filter_sets,
        })
    }

    pub fn work_dir(&self) -> PathBuf {
        work_dir(&self.root)
    }

    /// The top named `name`.
    pub fn top(&self, name: &str) -> Result<&Design> {
        let mut tops = self.designs.iter().filter(|d| d.is_top());
        tops.find(|d| d.name == name).with_context(|| {
            let tops: Vec<_> = self.designs.iter().filter(|d| d.is_top()).collect();
            match tops.is_empty() {
                true => format!("no top named `{name}`: the project has no tops"),
                false => {
                    let names: Vec<_> = tops.iter().map(|d| d.name.as_str()).collect();
                    format!("no top named `{name}`; tops are: {}", names.join(", "))
                }
            }
        })
    }

    /// The design a command line names: by its qualified name; by its plain
    /// name, if only one design has it; or as `TOP/NAME` for a shared design
    /// in one top's context.
    pub fn find(&self, name: &str) -> Result<Selected<'_>> {
        let just = |design| Selected {
            design,
            context: None,
        };
        if let Some(d) = self.designs.iter().find(|d| d.qualified() == name) {
            return Ok(just(d));
        }
        let plain: Vec<&Design> = self.designs.iter().filter(|d| d.name == name).collect();
        match plain.as_slice() {
            [] => {}
            [d] => return Ok(just(d)),
            several => {
                let names: Vec<String> = several.iter().map(|d| d.qualified()).collect();
                bail!(
                    "`{name}` names several designs: {}; give one in full",
                    names.join(", ")
                );
            }
        }
        if let Some((top, rest)) = name.split_once('/') {
            let shared = |d: &&Design| d.scope == Scope::Shared && d.name == rest;
            if let Some(design) = self.designs.iter().find(shared) {
                return Ok(Selected {
                    design,
                    context: Some(self.top(top)?),
                });
            }
        }
        let all: Vec<_> = self.designs.iter().map(|d| d.qualified()).collect();
        bail!("no design named `{name}`; designs are: {}", all.join(", "))
    }
}

/// Give each design below a top's directory that top as its scope, unless
/// its design file keeps it shared.
fn set_scopes(designs: &mut [Design], kept_shared: &BTreeSet<PathBuf>, diag: &mut Diagnostics) {
    let dir = |d: &Design| d.file.parent().map(Path::to_owned).unwrap_or_default();
    let tops: Vec<(PathBuf, String, PathBuf)> = designs
        .iter()
        .filter(|d| d.is_top())
        .map(|d| (dir(d), d.name.clone(), d.file.clone()))
        .collect();
    for d in designs.iter_mut() {
        let here = dir(d);
        // The nearest top above: the one with the longest directory.
        let above = tops
            .iter()
            .filter(|(top_dir, _, file)| here.starts_with(top_dir) && *file != d.file)
            .max_by_key(|(top_dir, ..)| top_dir.components().count());
        let Some((_, top, top_file)) = above else {
            continue;
        };
        if d.is_top() {
            diag.errors.push(anyhow!(
                "{}: the top `{}` is below the top `{top}` ({}); a top can't be inside another",
                d.file.display(),
                d.name,
                top_file.display()
            ));
        } else if !kept_shared.contains(&d.file) {
            d.scope = Scope::TopIp(top.clone());
        }
    }
}

/// The root of the repo `start` is in, if it is in one, without loading
/// its config: for the commands that need no project but read its
/// settings. `project` is the project file to use instead, if one is given.
pub fn find_root(start: &Path, project: Option<&Path>) -> Option<PathBuf> {
    locate(start, project).ok().map(|loc| loc.root)
}

/// A project's file, and the root of its repo.
pub struct Location {
    pub root: PathBuf,
    pub file: PathBuf,
}

/// The project file `project`, relative to `start`, if one is given, or
/// the one nearest above `start`, and the repo root it gives: its `root`
/// key, relative to its directory, or else its directory.
pub fn locate(start: &Path, project: Option<&Path>) -> Result<Location> {
    let file = match project {
        Some(file) => {
            let file = start.join(file);
            let file = crate::sys::canonicalize(&file)
                .with_context(|| format!("resolving {}", file.display()))?;
            if config::schema_of(&file)?.as_deref() != Some(PROJECT_SCHEMA) {
                bail!(
                    "{}: not a project file: it has no `schema: {PROJECT_SCHEMA}`",
                    file.display()
                );
            }
            file
        }
        None => find_project(start)?.1,
    };
    let dir = file.parent().context("a project file is in a directory")?;
    // A project file that doesn't parse is reported when it is loaded. Until
    // then, its root is its directory.
    let root = match config::parse::<RootKey>(&file).ok().and_then(|k| k.root) {
        Some(rel) => {
            let root = dir.join(&rel);
            crate::sys::canonicalize(&root).with_context(|| {
                format!(
                    "{}: root `{}` is not a directory",
                    file.display(),
                    rel.display()
                )
            })?
        }
        None => dir.to_owned(),
    };
    Ok(Location { root, file })
}

/// The `root` key of a project file, read before the rest.
#[derive(serde::Deserialize)]
struct RootKey {
    root: Option<PathBuf>,
}

/// The scratch directory of the repo at `root`, which holds each flow's jobs.
pub fn work_dir(root: &Path) -> PathBuf {
    root.join("scratch").join("doris")
}

/// The project file nearest above `start`, and its directory. Files of the
/// same name without the project schema are skipped.
fn find_project(start: &Path) -> Result<(PathBuf, PathBuf)> {
    let start = crate::sys::canonicalize(start)
        .with_context(|| format!("resolving {}", start.display()))?;
    for dir in start.ancestors() {
        if let Some(file) = find_config(dir, PROJECT_STEM, PROJECT_SCHEMA)? {
            return Ok((dir.to_owned(), file));
        }
    }
    bail!(
        "no {PROJECT_STEM}.{{{}}} with `schema: {PROJECT_SCHEMA}` in {} or any parent directory",
        config::EXTENSIONS.join(","),
        start.display()
    )
}

/// Add the files matching one of the project file's patterns to `files`.
fn expand(
    root: &Path,
    pattern: &str,
    files: &mut BTreeSet<PathBuf>,
    diag: &mut Diagnostics,
) -> Result<()> {
    let full = root.join(pattern);
    let full = full.to_str().context("non-UTF-8 config pattern")?;
    let mut matched = false;
    for path in glob::glob(full).with_context(|| format!("bad pattern `{pattern}`"))? {
        matched = true;
        files.insert(path?);
    }
    if !matched {
        diag.warnings
            .push(format!("config pattern `{pattern}` matches no files"));
    }
    Ok(())
}

struct Loader<'a> {
    root: &'a Path,
    /// Keyed by design file, so a design found both by a pattern and by a
    /// flow config file below it is loaded once. `None` marks a design file
    /// that failed to load, whose error has already been reported.
    designs: BTreeMap<PathBuf, Option<Design>>,
    /// The design files that set `scope: shared`.
    kept_shared: BTreeSet<PathBuf>,
    /// The project file's `tool`, which a flow config's roles fall back to.
    tool_defaults: &'a BTreeMap<String, RoleTools>,
    diag: &'a mut Diagnostics,
}

impl Loader<'_> {
    /// Load one file matched by a project file pattern.
    fn config_file(&mut self, file: &Path) -> Result<()> {
        match config::schema_of(file)?.as_deref() {
            Some(DESIGN_SCHEMA) => {
                if file.file_stem().and_then(|s| s.to_str()) != Some(DESIGN_STEM) {
                    bail!(
                        "{}: design files must be named `{DESIGN_STEM}.<ext>`, so flow config files can find them",
                        file.display()
                    );
                }
                self.design(file);
            }
            Some(testrig::SCHEMA) => {
                let cfg: TestrigConfig = config::load(file, testrig::SCHEMA)?;
                cfg.validate(self.tool_defaults.get(testrig::NAME))
                    .with_context(|| file.display().to_string())?;
                let cfg = cfg.resolve(file.parent().unwrap_or(self.root));
                let design_file = owning_design(self.root, file)?;
                let Some(design) = self.design(&design_file) else {
                    return Ok(());
                };
                if let Some(prev) = &design.testrig {
                    bail!(
                        "design `{}` has two testrig configs: {} and {}",
                        design.name,
                        prev.file.display(),
                        file.display()
                    );
                }
                design.testrig = Some(FlowConfig {
                    file: file.to_owned(),
                    config: cfg,
                });
            }
            Some(lint::SCHEMA) => {
                let cfg: LintConfig = config::load(file, lint::SCHEMA)?;
                cfg.validate(self.tool_defaults.get(lint::NAME))
                    .with_context(|| file.display().to_string())?;
                let design_file = owning_design(self.root, file)?;
                let Some(design) = self.design(&design_file) else {
                    return Ok(());
                };
                if let Some(prev) = &design.lint {
                    bail!(
                        "design `{}` has two lint configs: {} and {}",
                        design.name,
                        prev.file.display(),
                        file.display()
                    );
                }
                // Lint checks the design's own RTL, so there must be some.
                if design.core.is_none() {
                    bail!(
                        "{}: design `{}` has no `core` to lint; set it in {}",
                        file.display(),
                        design.name,
                        design.file.display()
                    );
                }
                design.lint = Some(FlowConfig {
                    file: file.to_owned(),
                    config: cfg,
                });
            }
            Some(schema @ (crossing::CDC_SCHEMA | crossing::RDC_SCHEMA)) => {
                let kind = [Crossing::Cdc, Crossing::Rdc]
                    .into_iter()
                    .find(|k| k.schema() == schema)
                    .expect("the schema is one of the two");
                let cfg: CrossingConfig = config::load(file, schema)?;
                cfg.validate(kind, self.tool_defaults.get(kind.name()))
                    .with_context(|| file.display().to_string())?;
                let cfg = cfg.resolve(file.parent().unwrap_or(self.root));
                let design_file = owning_design(self.root, file)?;
                let Some(design) = self.design(&design_file) else {
                    return Ok(());
                };
                // A check reads the design's own RTL and elaborates its top
                // by name, so there must be both.
                for (what, missing) in [
                    ("core", design.core.is_none()),
                    ("top", design.top.is_none()),
                ] {
                    if missing {
                        bail!(
                            "{}: design `{}` has no `{what}` to check; set it in {}",
                            file.display(),
                            design.name,
                            design.file.display()
                        );
                    }
                }
                let slot = match kind {
                    Crossing::Cdc => &mut design.cdc,
                    Crossing::Rdc => &mut design.rdc,
                };
                if let Some(prev) = slot {
                    bail!(
                        "design `{}` has two {} configs: {} and {}",
                        design.name,
                        kind.name(),
                        prev.file.display(),
                        file.display()
                    );
                }
                *slot = Some(FlowConfig {
                    file: file.to_owned(),
                    config: cfg,
                });
            }
            Some(fpga::SCHEMA) => {
                let cfg: FpgaConfig = config::load(file, fpga::SCHEMA)?;
                cfg.validate(self.tool_defaults.get(fpga::NAME))
                    .with_context(|| file.display().to_string())?;
                let design_file = owning_design(self.root, file)?;
                let Some(design) = self.design(&design_file) else {
                    return Ok(());
                };
                if let Some(prev) = &design.fpga {
                    bail!(
                        "design `{}` has two fpga configs: {} and {}",
                        design.name,
                        prev.file.display(),
                        file.display()
                    );
                }
                design.fpga = Some(FlowConfig {
                    file: file.to_owned(),
                    config: cfg,
                });
            }
            Some(other) => bail!(
                "{}: unknown schema `{other}`; known: {DESIGN_SCHEMA}, {}, {}, {}, {}, {}",
                file.display(),
                testrig::SCHEMA,
                lint::SCHEMA,
                crossing::CDC_SCHEMA,
                crossing::RDC_SCHEMA,
                fpga::SCHEMA
            ),
            None => bail!(
                "{}: matched a config pattern but has no `schema` key",
                file.display()
            ),
        }
        Ok(())
    }

    /// The design loaded from `file`, loading it on first use. `None` if it
    /// doesn't load; the error is reported once, on first use.
    fn design(&mut self, file: &Path) -> Option<&mut Design> {
        if !self.designs.contains_key(file) {
            self.diag.checked(file);
            let loaded = config::load::<DesignFile>(file, DESIGN_SCHEMA).and_then(|d| {
                config::check_tags(&d.tags).with_context(|| file.display().to_string())?;
                Ok(d)
            });
            let design = match loaded {
                Ok(d) => {
                    if d.scope == Some(ScopeKey::Shared) {
                        self.kept_shared.insert(file.to_owned());
                    }
                    Some(Design {
                        name: d.name,
                        file: file.to_owned(),
                        core: d.core,
                        top: d.top,
                        scope: match d.scope {
                            Some(ScopeKey::Top) => Scope::Top,
                            _ => Scope::Shared,
                        },
                        mappings: d.mappings,
                        tags: d.tags,
                        testrig: None,
                        lint: None,
                        cdc: None,
                        rdc: None,
                        fpga: None,
                    })
                }
                Err(e) => {
                    self.diag.errors.push(e);
                    None
                }
            };
            self.designs.insert(file.to_owned(), design);
        }
        self.designs.get_mut(file).expect("inserted above").as_mut()
    }
}

/// The design file nearest above `flow_file`, no higher than `root`.
fn owning_design(root: &Path, flow_file: &Path) -> Result<PathBuf> {
    let start = flow_file.parent().unwrap_or(root);
    for dir in start.ancestors() {
        if let Some(file) = find_config(dir, DESIGN_STEM, DESIGN_SCHEMA)? {
            return Ok(file);
        }
        if dir == root {
            break;
        }
    }
    bail!(
        "{}: no {DESIGN_STEM}.{{{}}} with `schema: {DESIGN_SCHEMA}` in its directory or any parent within the repo",
        flow_file.display(),
        config::EXTENSIONS.join(",")
    )
}

/// The config file `<stem>.<ext>` in `dir` with `schema`, if there is one.
/// Files of that name with another schema, or none, are not ours.
fn find_config(dir: &Path, stem: &str, schema: &str) -> Result<Option<PathBuf>> {
    let mut found = Vec::new();
    for ext in config::EXTENSIONS {
        let path = dir.join(format!("{stem}.{ext}"));
        if path.is_file() && config::schema_of(&path)?.as_deref() == Some(schema) {
            found.push(path);
        }
    }
    match found.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        _ => bail!(
            "more than one `{schema}` file named {stem}.* in {}: pick one format",
            dir.display()
        ),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("doris-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        // As discovery sees it: the temp directory may be behind a symlink
        // (macOS) or a short name (Windows).
        crate::sys::canonicalize(&d).unwrap()
    }

    /// Write `text` to `root/rel`, creating directories.
    fn put(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn design(name: &str) -> String {
        format!("{{\n  schema: dv/design/1\n  name: {name}\n  core: a::b\n}}\n")
    }

    /// A minimal testrig.hjson, with `extra` lines added.
    fn testrig(extra: &str) -> String {
        format!(
            "// comment\n{{\n  schema: dv/testrig/1\n  arch: rv64icxcheri\n{extra}  tool: {{\n    dut: xcelium\n    reference: sail\n  }}\n  reference: {{\n    source: ../sail\n  }}\n  engine: {{\n    source: ../qcv\n  }}\n  dut: {{\n    core: a::tb\n    top: tb\n  }}\n}}\n"
        )
    }

    fn project(root: &Path) {
        put(
            root,
            "project.hjson",
            "{\n  schema: dv/project/1\n  configs: [\n    \"ip/*/design.hjson\"\n    \"ip/*/dv/**/testrig.hjson\"\n  ]\n}\n",
        );
    }

    /// The repo, which must load without errors.
    fn discover(start: &Path) -> Repo {
        let (repo, diag) = Repo::discover(start, None).unwrap();
        let errors: Vec<String> = diag.errors.iter().map(|e| format!("{e:#}")).collect();
        assert!(errors.is_empty(), "{errors:#?}");
        repo.unwrap()
    }

    /// The errors loading the repo, which must be at least one, joined.
    fn discover_err(root: &Path) -> String {
        let (_, diag) = Repo::discover(root, None).unwrap();
        assert!(!diag.errors.is_empty(), "discovery should fail");
        let errors: Vec<String> = diag.errors.iter().map(|e| format!("{e:#}")).collect();
        errors.join("\n")
    }

    #[test]
    fn flow_configs_belong_to_the_design_above_them() {
        let root = tmp("repo");
        project(&root);
        put(&root, "ip/aes/design.hjson", &design("aes"));
        put(&root, "ip/aes/dv/testrig.hjson", &testrig(""));
        // Files with our names but not our schemas, nearer the start.
        put(
            &root,
            "ip/aes/dv/project.hjson",
            "{\n  name: unrelated\n}\n",
        );
        put(&root, "ip/aes/dv/design.hjson", "{\n  name: unrelated\n}\n");
        // A design with no flows yet is still a design.
        put(&root, "ip/kmac/design.hjson", &design("kmac"));

        let repo = discover(&root.join("ip/aes/dv"));
        assert_eq!(repo.root, crate::sys::canonicalize(&root).unwrap());
        let names: Vec<_> = repo.designs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["aes", "kmac"]);
        let aes = &repo.designs[0];
        assert_eq!(aes.core.as_deref(), Some("a::b"));
        let cfg = &aes.testrig.as_ref().unwrap().config;
        // Paths are relative to the config file.
        assert_eq!(cfg.reference.source, repo.root.join("ip/aes/sail"));
        assert!(repo.designs[1].testrig.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_unknown_keys() {
        let root = tmp("unknown");
        project(&root);
        put(&root, "ip/aes/design.hjson", &design("aes"));
        put(&root, "ip/aes/dv/testrig.hjson", &testrig("  achr: x\n"));
        let err = discover_err(&root);
        assert!(err.contains("achr"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_project_file_names_filter_sets() {
        let root = tmp("sets");
        let sets = "  filters: {\n    pr: {\n      include: [\n        tag=fast\n      ]\n      exclude: [\n        \"tool=x*\"\n      ]\n    }\n    nightly: {\n    }\n  }\n";
        put(
            &root,
            "project.hjson",
            &format!(
                "{{\n  schema: dv/project/1\n  configs: [\n    \"ip/*/design.hjson\"\n  ]\n{sets}}}\n"
            ),
        );
        put(&root, "ip/aes/design.hjson", &design("aes"));
        let repo = discover(&root);
        let pr = &repo.filter_sets["pr"];
        assert_eq!((pr.include.len(), pr.exclude.len()), (1, 1));
        assert_eq!(pr.include[0].to_string(), "tag=fast");
        assert!(repo.filter_sets["nightly"].include.is_empty());

        // A filter that can't be read, and a set that can't be named.
        let bad = sets
            .replace("tag=fast", "colour=red")
            .replace("nightly", "\"a b\"");
        put(
            &root,
            "project.hjson",
            &format!(
                "{{\n  schema: dv/project/1\n  configs: [\n    \"ip/*/design.hjson\"\n  ]\n{bad}}}\n"
            ),
        );
        let err = discover_err(&root);
        assert!(
            err.contains("filters.pr: `colour=red`: no key `colour`"),
            "{err}"
        );
        assert!(
            err.contains("filters.a b: a filter set's name is made of"),
            "{err}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn design_files_and_flow_configs_have_tags() {
        let root = tmp("tags");
        project(&root);
        let tagged = design("aes").replace("}\n", "  tags: [\n    dv\n    needs-foundry\n  ]\n}\n");
        put(&root, "ip/aes/design.hjson", &tagged);
        put(
            &root,
            "ip/aes/dv/testrig.hjson",
            &testrig("  tags: [\n    slow\n  ]\n"),
        );
        let repo = discover(&root);
        let aes = &repo.designs[0];
        assert_eq!(aes.tags, ["dv", "needs-foundry"]);
        assert_eq!(aes.testrig.as_ref().unwrap().config.tags, ["slow"]);

        // A tag a filter couldn't name.
        put(
            &root,
            "ip/aes/dv/testrig.hjson",
            &testrig("  tags: [\n    \"a=b\"\n  ]\n"),
        );
        let err = discover_err(&root);
        assert!(err.contains("tag `a=b`: a tag is made of"), "{err}");
        put(&root, "ip/aes/dv/testrig.hjson", &testrig(""));
        put(
            &root,
            "ip/aes/design.hjson",
            &design("aes").replace("}\n", "  tags: [\n    \"*\"\n  ]\n}\n"),
        );
        let err = discover_err(&root);
        assert!(err.contains("tag `*`"), "{err}");
        assert!(
            err.replace('\\', "/").contains("ip/aes/design.hjson"),
            "{err}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_flow_config_without_design() {
        let root = tmp("orphan");
        project(&root);
        put(&root, "ip/aes/dv/testrig.hjson", &testrig(""));
        let err = discover_err(&root);
        assert!(err.contains("no design.{"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_two_configs_for_one_design() {
        let root = tmp("twice");
        project(&root);
        put(&root, "ip/aes/design.hjson", &design("aes"));
        put(&root, "ip/aes/dv/a/testrig.hjson", &testrig(""));
        put(&root, "ip/aes/dv/b/testrig.hjson", &testrig(""));
        let err = discover_err(&root);
        assert!(err.contains("two testrig configs"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cdc_and_rdc_configs_check_a_design_with_a_core_and_a_top() {
        let root = tmp("crossing");
        put(
            &root,
            "project.hjson",
            "{\n  schema: dv/project/1\n  configs: [\n    \"ip/*/cdc/cdc.hjson\"\n    \"ip/*/rdc/rdc.hjson\"\n  ]\n}\n",
        );
        let chip = "{\n  schema: dv/design/1\n  name: chip\n  core: a:b:chip\n  top: chip\n}\n";
        put(&root, "ip/chip/design.hjson", chip);
        let cdc = "{\n  schema: dv/cdc/1\n  tool: {\n    checker: meridiancdc\n  }\n  constraints: [\n    ../syn/chip.sdc\n  ]\n}\n";
        let rdc = "{\n  schema: dv/rdc/1\n  tool: {\n    checker: meridianrdc\n  }\n  reset_scenarios: scenarios.tcl\n  fail_on: [\n    error\n  ]\n}\n";
        put(&root, "ip/chip/cdc/cdc.hjson", cdc);
        put(&root, "ip/chip/rdc/rdc.hjson", rdc);
        let repo = discover(&root);
        let d = &repo.designs[0];
        let cdc_cfg = &d.cdc.as_ref().unwrap().config;
        // The core's `syn` target, and paths from the config's directory.
        assert_eq!(cdc_cfg.target, "syn");
        assert_eq!(cdc_cfg.constraints, [root.join("ip/chip/syn/chip.sdc")]);
        assert_eq!(
            cdc_cfg.fail_on,
            [
                crate::tools::Level::Error,
                crate::tools::Level::Warning,
                crate::tools::Level::Review
            ]
        );
        let rdc_cfg = &d.rdc.as_ref().unwrap().config;
        assert_eq!(
            rdc_cfg.reset_scenarios.as_deref(),
            Some(root.join("ip/chip/rdc/scenarios.tcl").as_path())
        );
        assert_eq!(rdc_cfg.fail_on, [crate::tools::Level::Error]);

        for (file, text, why) in [
            // Each flow's checker is of its own kind.
            (
                "ip/chip/cdc/cdc.hjson",
                cdc.replace("meridiancdc", "meridianrdc"),
                "unknown CDC checker `meridianrdc`",
            ),
            // Reset scenarios and waves are RDC's.
            (
                "ip/chip/cdc/cdc.hjson",
                cdc.replace("  constraints", "  waves: true\n  constraints"),
                "a CDC check writes no waves",
            ),
            (
                "ip/chip/cdc/cdc.hjson",
                cdc.replace("  constraints", "  reset_scenarios: s.tcl\n  constraints"),
                "a CDC check has no reset scenarios",
            ),
            (
                "ip/chip/rdc/rdc.hjson",
                rdc.replace("error", "fatal"),
                "unknown variant `fatal`",
            ),
        ] {
            put(&root, file, &text);
            let err = discover_err(&root);
            assert!(err.contains(why), "{err}");
            put(&root, "ip/chip/cdc/cdc.hjson", cdc);
            put(&root, "ip/chip/rdc/rdc.hjson", rdc);
        }

        // A check elaborates the design's top by name.
        put(
            &root,
            "ip/chip/design.hjson",
            &chip.replace("  top: chip\n", ""),
        );
        let err = discover_err(&root);
        assert!(err.contains("design `chip` has no `top` to check"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_design_can_configure_several_flows() {
        let root = tmp("lint");
        put(
            &root,
            "project.hjson",
            "{\n  schema: dv/project/1\n  configs: [\n    \"ip/*/lint/lint.hjson\"\n    \"ip/*/dv/testrig.hjson\"\n  ]\n}\n",
        );
        let lint = "{\n  schema: dv/lint/1\n  tool: {\n    linter: verilator\n  }\n  mappings: [\n    a:b:c\n  ]\n}\n";
        put(&root, "ip/aes/design.hjson", &design("aes"));
        put(&root, "ip/aes/lint/lint.hjson", lint);
        put(&root, "ip/aes/dv/testrig.hjson", &testrig(""));
        let repo = discover(&root);
        let cfg = &repo.designs[0].lint.as_ref().unwrap().config;
        assert_eq!(cfg.linters(), ["verilator"]);
        // The core's `lint` target, unless the config names another.
        assert_eq!(cfg.target, "lint");
        assert_eq!(cfg.mappings, ["a:b:c"]);
        assert!(repo.designs[0].testrig.is_some());

        put(
            &root,
            "ip/aes/lint/lint.hjson",
            &lint.replace("verilator", "spyglass"),
        );
        let err = discover_err(&root);
        assert!(err.contains("unknown linter `spyglass`"), "{err}");

        // Several linters, each named once.
        let several = |tools: &str| lint.replace("linter: verilator", tools);
        put(
            &root,
            "ip/aes/lint/lint.hjson",
            &several("linter: [\n      verilator\n      verible\n      slang\n    ]"),
        );
        let repo = discover(&root);
        let cfg = &repo.designs[0].lint.as_ref().unwrap().config;
        assert_eq!(cfg.linters(), ["verilator", "verible", "slang"]);
        for (tools, why) in [
            (
                "linter: [\n      verible\n      verible\n    ]",
                "tool.linter: linter `verible` is named twice",
            ),
            ("linter: []", "no linter for role `linter`"),
            ("", "no linter for role `linter`"),
            (
                "simulator: xcelium",
                "tool.simulator: the lint flow has no role `simulator`; its roles are: linter",
            ),
            (
                "linter: slang\n  }\n  tools: {\n    xcelium: {}",
                "tools.xcelium: `xcelium` can fill no role of the lint flow",
            ),
        ] {
            put(&root, "ip/aes/lint/lint.hjson", &several(tools));
            let err = discover_err(&root);
            assert!(err.contains(why), "{err}");
        }
        // A linter has options under its name, then the step's.
        put(
            &root,
            "ip/aes/lint/lint.hjson",
            &several(
                "linter: slang\n  }\n  tools: {\n    slang: {\n      lint: {\n        args: [\n          -Wextra\n        ]\n      }\n    }",
            ),
        );
        let repo = discover(&root);
        let cfg = &repo.designs[0].lint.as_ref().unwrap().config;
        assert_eq!(cfg.linters(), ["slang"]);
        assert_eq!(cfg.tools.json("slang"), r#"{"lint":{"args":["-Wextra"]}}"#);

        // There is nothing to lint in a design with no RTL core.
        put(&root, "ip/aes/lint/lint.hjson", lint);
        put(
            &root,
            "ip/aes/design.hjson",
            "{\n  schema: dv/design/1\n  name: aes\n}\n",
        );
        let err = discover_err(&root);
        assert!(err.contains("has no `core` to lint"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_two_designs_with_one_name() {
        let root = tmp("samename");
        project(&root);
        put(&root, "ip/a/design.hjson", &design("aes"));
        put(&root, "ip/b/design.hjson", &design("aes"));
        let err = discover_err(&root);
        assert!(err.contains("two designs are named `aes`"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    /// A project whose patterns find every design file.
    fn project_with_tops(root: &Path) {
        put(
            root,
            "project.hjson",
            "{\n  schema: dv/project/1\n  configs: [\n    \"hw/**/design.hjson\"\n  ]\n}\n",
        );
    }

    fn top(name: &str) -> String {
        design(name).replace("}\n", "  scope: top\n  mappings: [\n    m:m:top\n  ]\n}\n")
    }

    #[test]
    fn designs_below_a_top_are_its_own() {
        let root = tmp("scopes");
        project_with_tops(&root);
        put(&root, "hw/top_a/design.hjson", &top("a"));
        put(&root, "hw/top_a/ip/gpio/design.hjson", &design("gpio"));
        put(&root, "hw/top_b/design.hjson", &top("b"));
        put(&root, "hw/top_b/ip/gpio/design.hjson", &design("gpio"));
        // Below a top, but kept shared.
        put(
            &root,
            "hw/top_b/ip/tlul/design.hjson",
            &design("tlul").replace("}\n", "  scope: shared\n}\n"),
        );
        put(&root, "hw/ip/uart/design.hjson", &design("uart"));

        let repo = discover(&root);
        let names: Vec<_> = repo.designs.iter().map(|d| d.qualified()).collect();
        assert_eq!(names, ["a", "a/gpio", "b", "b/gpio", "tlul", "uart"]);
        let scopes: Vec<_> = repo.designs.iter().map(|d| d.scope.label()).collect();
        assert_eq!(scopes, ["top", "a", "top", "b", "shared", "shared"]);
        assert_eq!(repo.designs[0].mappings, ["m:m:top"]);

        // By qualified name, by a plain name only one design has, and as a
        // shared design in one top's context.
        let find = |n: &str| repo.find(n);
        let found = |n: &str| {
            let s = find(n).unwrap();
            (s.design.qualified(), s.context.map(|t| t.name.clone()))
        };
        assert_eq!(found("b/gpio"), ("b/gpio".to_owned(), None));
        assert_eq!(found("uart"), ("uart".to_owned(), None));
        assert_eq!(found("a/uart"), ("uart".to_owned(), Some("a".to_owned())));
        let err = |n: &str| format!("{:#}", find(n).err().unwrap());
        assert!(err("gpio").contains("several designs: a/gpio, b/gpio"));
        assert!(err("c/uart").contains("no top named `c`; tops are: a, b"));
        assert!(err("a/nothing").contains("no design named `a/nothing`"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_names_that_would_clash_in_a_context() {
        let root = tmp("clash");
        project_with_tops(&root);
        put(&root, "hw/top_a/design.hjson", &top("a"));
        put(&root, "hw/top_a/ip/gpio/design.hjson", &design("gpio"));
        put(&root, "hw/ip/gpio/design.hjson", &design("gpio"));
        let err = discover_err(&root);
        assert!(
            err.contains("`a/gpio` has the name of the shared design `gpio`"),
            "{err}"
        );

        // A top inside a top, and a name a job ID couldn't hold.
        put(&root, "hw/ip/gpio/design.hjson", &design("x/y"));
        put(&root, "hw/top_a/sub/design.hjson", &top("b"));
        let err = discover_err(&root);
        assert!(err.contains("a top can't be inside another"), "{err}");
        assert!(err.contains("the name `x/y` has a `/`"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_unknown_tools() {
        let root = tmp("tool");
        project(&root);
        put(&root, "ip/aes/design.hjson", &design("aes"));
        put(
            &root,
            "ip/aes/dv/testrig.hjson",
            &testrig("").replace("dut: xcelium", "dut: vcs"),
        );
        let err = discover_err(&root);
        assert!(err.contains("unknown simulator `vcs`"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discover_reports_every_problem() {
        let root = tmp("validate");
        project(&root);
        // A bad design file, reached both by a pattern and from its flow
        // config, is reported once.
        put(
            &root,
            "ip/aes/design.hjson",
            "{\n  schema: dv/design/1\n}\n",
        );
        put(&root, "ip/aes/dv/testrig.hjson", &testrig(""));
        put(&root, "ip/kmac/design.hjson", &design("kmac"));
        put(&root, "ip/kmac/dv/testrig.hjson", &testrig("  achr: x\n"));
        put(&root, "ip/hmac/design.hjson", &design("hmac"));

        let (repo, diag) = Repo::discover(&root, None).unwrap();
        let errors: Vec<String> = diag.errors.iter().map(|e| format!("{e:#}")).collect();
        assert_eq!(errors.len(), 2, "{errors:#?}");
        assert!(errors[0].contains("missing field `name`"), "{errors:#?}");
        assert!(errors[1].contains("achr"), "{errors:#?}");
        assert_eq!(diag.checked.len(), 6);
        // The good designs still load.
        let names: Vec<_> = repo.unwrap().designs.into_iter().map(|d| d.name).collect();
        assert_eq!(names, ["hmac", "kmac"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_project_file_can_be_given_and_name_its_root() {
        let root = tmp("located");
        put(&root, "ip/aes/design.hjson", &design("aes"));
        // Kept below the root, which it names; its patterns are the root's.
        put(
            &root,
            "util/doris/project.hjson",
            "{\n  schema: dv/project/1\n  root: ../..\n  configs: [\n    \"ip/*/design.hjson\"\n  ]\n}\n",
        );
        let file = Path::new("util/doris/project.hjson");
        let (repo, diag) = Repo::discover(&root, Some(file)).unwrap();
        assert!(diag.errors.is_empty(), "{:?}", diag.errors);
        let repo = repo.unwrap();
        assert_eq!(repo.root, crate::sys::canonicalize(&root).unwrap());
        assert_eq!(repo.designs[0].name, "aes");
        assert_eq!(find_root(&root, Some(file)), Some(repo.root.clone()));
        // Not found by walking up: it is not at the root.
        assert!(Repo::discover(&root, None).is_err());

        // A file without the project schema, and a root that isn't there.
        let err = |f: &str| format!("{:#}", locate(&root, Some(Path::new(f))).err().unwrap());
        assert!(err("ip/aes/design.hjson").contains("not a project file"));
        put(
            &root,
            "util/doris/bad.hjson",
            "{\n  schema: dv/project/1\n  root: ../gone\n  configs: []\n}\n",
        );
        assert!(err("util/doris/bad.hjson").contains("root `../gone` is not a directory"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discover_warns_on_patterns_matching_nothing() {
        let root = tmp("nomatch");
        project(&root);
        put(&root, "ip/aes/design.hjson", &design("aes"));
        let (_, diag) = Repo::discover(&root, None).unwrap();
        assert!(diag.errors.is_empty());
        assert_eq!(diag.warnings.len(), 1, "{:?}", diag.warnings);
        assert!(diag.warnings[0].contains("testrig.hjson"));
        fs::remove_dir_all(root).unwrap();
    }
}
