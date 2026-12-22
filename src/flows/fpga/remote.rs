// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The FPGA flow on a board elsewhere: the working tree goes as a snapshot,
//! with a script that checks it out and runs the project's command, to a
//! backend that runs the script beside the board.

use std::fs;
use std::path::Path;

use anyhow::{Result, bail};
use serde::Deserialize;

use super::{FpgaConfig, RESULTS_DIR, check_command, invocation, verdict_by_exit};
use crate::exec::StepReport;
use crate::repo::Repo;
use crate::snapshot::{self, Snapshot};
use crate::step::{Action, Outcome, Precheck, Step};

/// How a job reaches a board elsewhere: the `remote` key of an FPGA config.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    /// The backend's command, which runs the job's script beside a board and
    /// brings its results back.
    pub submit: Vec<String>,
    /// A commit the board's host can fetch, such as `upstream/main`, so the
    /// snapshot need only hold what is beyond it.
    #[serde(default)]
    pub base: Option<String>,
    /// Where the board's host fetches the base from, tried in order.
    #[serde(default)]
    pub fetch: Vec<String>,
}

/// The placeholders `remote.submit` may use.
const SUBMIT_PLACEHOLDERS: &[&str] = &["board", "job", "results"];

const SNAPSHOT_STEP: &str = "snapshot";
const SCRIPT_STEP: &str = "script";
const SUBMIT_STEP: &str = "submit";

/// The script, in the job directory, that the backend runs.
const SCRIPT_FILE: &str = "run.sh";

/// The exit code of a script that couldn't check the snapshot out, kept
/// apart from the codes of the project's command.
const SETUP_FAILED: i32 = 125;

impl Remote {
    pub fn validate(&self) -> Result<()> {
        check_command("remote.submit", &self.submit, SUBMIT_PLACEHOLDERS)?;
        if self.base.as_ref().is_some_and(|b| b.trim().is_empty()) {
            bail!("remote.base: name a commit, such as `upstream/main`, or leave it out");
        }
        match (&self.base, self.fetch.is_empty()) {
            (Some(_), true) => bail!("remote.fetch: say where the board's host gets the base"),
            (None, false) => bail!("remote.fetch: only used with a `remote.base`"),
            _ => Ok(()),
        }
    }
}

/// The steps of a job run through `remote`: take the snapshot, put it in a
/// job directory with the script that runs it, and submit that.
pub(super) fn steps(repo: &Repo, cfg: &FpgaConfig, remote: &Remote, work: &Path) -> Vec<Step> {
    let dir = work.join(SNAPSHOT_STEP);
    let (root, base, exclude) = (repo.root.clone(), remote.base.clone(), repo.work_dir());
    let take = move |dir: &Path| -> Result<()> {
        snapshot::take(&root, base.as_deref(), &exclude, dir).map(|_| ())
    };
    let mut snap = Step::with_action(
        SNAPSHOT_STEP,
        dir.clone(),
        Action::InProcess(Box::new(take)),
    )
    .output("bundle", dir.join(snapshot::BUNDLE_FILE))
    .output("snapshot", dir.join(snapshot::SNAPSHOT_FILE))
    .precheck(Precheck::Program("git".into()));
    // Never cached: it reads the whole working tree.
    snap.volatile = true;

    let dir = work.join(SCRIPT_STEP);
    let (bundle, record) = (snap.artefact("bundle"), snap.artefact("snapshot"));
    let (bundle_file, record_file) = (bundle.path.clone(), record.path.clone());
    let (command, board, fetch) = (cfg.command.clone(), cfg.board.clone(), remote.fetch.clone());
    let write = move |dir: &Path| -> Result<()> {
        // The base the snapshot was taken against, known only once it was.
        let snap: Snapshot = serde_json::from_slice(&fs::read(&record_file)?)?;
        fs::copy(&bundle_file, dir.join(snapshot::BUNDLE_FILE))?;
        let text = script(&command, &board, &fetch, snap.base.as_deref());
        crate::tree::write_atomic(&dir.join(SCRIPT_FILE), text)
    };
    let script = Step::with_action(SCRIPT_STEP, dir.clone(), Action::InProcess(Box::new(write)))
        .reads(&bundle)
        .reads(&record)
        .output("job", &dir);

    let job = script.artefact("job");
    let dir = work.join(SUBMIT_STEP);
    let results = dir.join(RESULTS_DIR);
    let values = [
        ("board", cfg.board.as_str()),
        ("job", &job.path.to_string_lossy()),
        ("results", &results.to_string_lossy()),
    ];
    let inv = invocation(&remote.submit, &values, &repo.root, &results);
    let submit = Step::exec(SUBMIT_STEP, dir, inv)
        .reads(&job)
        .output("results", &results);

    vec![snap, script, verdict_by_exit(submit)]
}

/// The snapshot a job's run sent, if its snapshot step passed.
pub(super) fn snapshot(work: &Path, reports: &[StepReport]) -> Option<Snapshot> {
    let passed = reports
        .iter()
        .any(|r| r.name == SNAPSHOT_STEP && r.outcome == Outcome::Passed);
    if !passed {
        return None;
    }
    let file = work.join(SNAPSHOT_STEP).join(snapshot::SNAPSHOT_FILE);
    serde_json::from_slice(&fs::read(file).ok()?).ok()
}

/// The script the backend runs in a copy of the job directory: it checks the
/// snapshot out, runs the project's `command` in it, and leaves the results
/// in `results/`. It exits with the command's code.
fn script(command: &[String], board: &str, fetch: &[String], base: Option<&str>) -> String {
    let mut s = String::from(
        "#!/bin/sh\n\
         # Made by doris: check out the snapshot beside this script, and run the\n\
         # project's command in it.\n\
         set -eu\n\
         job=$(pwd)\n\
         results=\"$job/results\"\n\
         mkdir -p \"$results\"\n\
         git init -q \"$job/work\"\n\
         cd \"$job/work\"\n",
    );
    if let Some(base) = base {
        let sources: Vec<String> = fetch.iter().map(|f| quote(f)).collect();
        s += &format!(
            "# A mirror owned by another user needs a safe.directory exception, which\n\
             # git reads only from global config: this script's own.\n\
             export GIT_CONFIG_GLOBAL=\"$job/gitconfig\"\n\
             for source in {sources}; do\n\
             \x20   [ -d \"$source\" ] && git config --global --add safe.directory \"$source\"\n\
             \x20   git fetch -q --depth 1 \"$source\" {base} && break\n\
             done\n\
             if ! git cat-file -e {base}^{{commit}} 2>/dev/null; then\n\
             \x20   echo \"doris: no source has the base, {base}\" >&2\n\
             \x20   exit {SETUP_FAILED}\n\
             fi\n",
            sources = sources.join(" "),
            base = quote(base),
        );
    }
    let argv: Vec<String> = command.iter().map(|a| shell_arg(a, board)).collect();
    s += &format!(
        "git fetch -q \"$job/{bundle}\" {bundle_ref}\n\
         git -c advice.detachedHead=false checkout -q FETCH_HEAD\n\
         exec {argv}\n",
        bundle = snapshot::BUNDLE_FILE,
        bundle_ref = snapshot::BUNDLE_REF,
        argv = argv.join(" "),
    );
    s
}

/// `arg` as one shell word, with `{board}` filled in and `{results}` the
/// script's `$results`, which is known only where it runs.
fn shell_arg(arg: &str, board: &str) -> String {
    let arg = arg.replace("{board}", board);
    let pieces: Vec<String> = arg.split("{results}").map(quote).collect();
    pieces.join("\"$results\"")
}

/// `s` single-quoted for the shell.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::Command;

    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("doris-remote-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    /// An upstream, and a clone of it with an uncommitted change.
    fn repos(root: &Path) -> (PathBuf, PathBuf) {
        let (up, dev) = (root.join("up"), root.join("dev"));
        fs::create_dir_all(&up).unwrap();
        git(&up, &["init", "-q", "-b", "main"]);
        fs::write(up.join("a.txt"), "a\n").unwrap();
        git(&up, &["add", "-A"]);
        git(&up, &["commit", "-q", "-m", "one"]);
        git(root, &["clone", "-q", "up", "dev"]);
        fs::write(dev.join("a.txt"), "a changed\n").unwrap();
        (up, dev)
    }

    /// Make a job directory of `dev`'s snapshot against `base`, as the
    /// script step does, and run its script as a backend would. Its exit
    /// code, and the `out` file the command leaves in the results.
    fn run_job(root: &Path, dev: &Path, base: Option<&str>, fetch: &[String]) -> (i32, String) {
        let snap = snapshot::take(dev, base, &dev.join("scratch"), &root.join("snap")).unwrap();
        let job = root.join("job");
        fs::create_dir_all(&job).unwrap();
        fs::copy(
            root.join("snap").join(snapshot::BUNDLE_FILE),
            job.join(snapshot::BUNDLE_FILE),
        )
        .unwrap();
        // The command copies a file of the working tree into the results,
        // and exits with 3, as failing tests might.
        let command: Vec<String> = ["sh", "-c", "cp a.txt \"$1/out\"; exit 3", "sh", "{results}"]
            .map(String::from)
            .into();
        let text = script(&command, "cw340", fetch, snap.base.as_deref());
        fs::write(job.join(SCRIPT_FILE), text).unwrap();
        let status = Command::new("sh")
            .arg(SCRIPT_FILE)
            .current_dir(&job)
            .status()
            .unwrap();
        let out = fs::read_to_string(job.join("results/out")).unwrap_or_default();
        (status.code().unwrap(), out)
    }

    #[test]
    fn the_script_runs_the_command_on_the_snapshot_from_the_first_source_with_the_base() {
        let root = tmp("base");
        let (up, dev) = repos(&root);
        let fetch = [root.join("nowhere"), up].map(|p| p.to_string_lossy().into_owned());
        let (code, out) = run_job(&root, &dev, Some("origin/main"), &fetch);
        assert_eq!((code, out.as_str()), (3, "a changed\n"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn without_a_base_the_script_needs_nothing_but_the_bundle() {
        let root = tmp("nobase");
        let (_, dev) = repos(&root);
        let (code, out) = run_job(&root, &dev, None, &[]);
        assert_eq!((code, out.as_str()), (3, "a changed\n"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_base_no_source_has_is_a_setup_failure() {
        let root = tmp("nosource");
        let (_, dev) = repos(&root);
        let fetch = [root.join("nowhere").to_string_lossy().into_owned()];
        let (code, out) = run_job(&root, &dev, Some("origin/main"), &fetch);
        assert_eq!((code, out.as_str()), (SETUP_FAILED, ""));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_argument_is_one_shell_word_with_the_results_left_to_the_script() {
        assert_eq!(shell_arg("--board={board}", "cw340"), "'--board=cw340'");
        assert_eq!(
            shell_arg("--out={results}/x", "cw340"),
            "'--out='\"$results\"'/x'"
        );
        assert_eq!(shell_arg("it's", "cw340"), r"'it'\''s'");
    }

    #[test]
    fn a_base_needs_somewhere_to_fetch_it_from() {
        let remote = |base: Option<&str>, fetch: &[&str]| Remote {
            submit: vec!["submit".into(), "{job}".into()],
            base: base.map(String::from),
            fetch: fetch.iter().map(|s| s.to_string()).collect(),
        };
        assert!(remote(None, &[]).validate().is_ok());
        assert!(
            remote(Some("upstream/main"), &["/mirror"])
                .validate()
                .is_ok()
        );
        let e = remote(Some("upstream/main"), &[]).validate().unwrap_err();
        assert!(e.to_string().contains("remote.fetch"), "{e}");
        let e = remote(None, &["/mirror"]).validate().unwrap_err();
        assert!(e.to_string().contains("only used with"), "{e}");
    }
}
