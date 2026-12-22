// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The snapshot: the working tree as a commit, and a bundle of what it has
//! that a base commit has not. Uncommitted and untracked files are in it;
//! ignored ones are not. Nothing in the repository changes: no ref, nor the
//! index, nor the working tree, nor its objects.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// The bundle, in the directory [`take`] writes to.
pub const BUNDLE_FILE: &str = "snapshot.bundle";
/// What the snapshot is, in the directory [`take`] writes to.
pub const SNAPSHOT_FILE: &str = "snapshot.json";
/// The ref the bundle names its commit by. Fetching it from the bundle needs
/// no such ref in the repository it came from.
pub const BUNDLE_REF: &str = "refs/doris/snapshot";
/// The scratch repository's directory, in the directory [`take`] writes to,
/// while it runs.
const SCRATCH_DIR: &str = "snapshot.git";

/// A snapshot of the working tree, as [`take`] records it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// The commit of the working tree. The same tree on the same `HEAD` and
    /// branch is the same commit.
    pub commit: String,
    /// The merge-base of `HEAD` and the `base` given to [`take`]: the commit
    /// the bundle needs to be fetched into a repository. `None` if no base
    /// was given, and the bundle needs nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// The bundle's size.
    pub bytes: u64,
}

/// Take a snapshot of the working tree of the repository at `root`, leaving
/// out `exclude`, and write the bundle and what it is into `dir`, so another
/// machine can check out exactly what is on disk here.
pub fn take(root: &Path, base: Option<&str>, exclude: &Path, dir: &Path) -> Result<Snapshot> {
    let top = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?);
    // With a base, the bundle holds only what the receiver lacks; without
    // one, it holds the whole tree, for a receiver with nothing.
    let base = match base {
        Some(base) => Some(git(&top, &["merge-base", "HEAD", base]).with_context(|| {
            format!("finding what `HEAD` and the base, `{base}`, have in common")
        })?),
        None => None,
    };
    let dir = std::path::absolute(dir)?;
    fs::create_dir_all(&dir)?;

    let scratch = Scratch::new(&top, &dir)?;
    let tree = scratch.write_tree(exclude)?;
    // On `HEAD` only with a base: a parent would pull its history into the bundle.
    let commit = scratch.commit(&tree, base.is_some())?;
    let bundle = dir.join(BUNDLE_FILE);
    scratch.bundle(&commit, base.as_deref(), &bundle)?;

    let snapshot = Snapshot {
        commit,
        base,
        bytes: fs::metadata(&bundle)?.len(),
    };
    crate::tree::write_atomic(
        &dir.join(SNAPSHOT_FILE),
        serde_json::to_string_pretty(&snapshot)? + "\n",
    )?;
    Ok(snapshot)
}

/// A scratch repository the snapshot is made in, so the user's is left
/// untouched. Deleted when dropped.
struct Scratch {
    /// The repository's working tree.
    top: PathBuf,
    git_dir: PathBuf,
}

impl Scratch {
    fn new(top: &Path, dir: &Path) -> Result<Self> {
        let git_dir = dir.join(SCRATCH_DIR);
        // One an interrupted run left.
        if git_dir.exists() {
            fs::remove_dir_all(&git_dir)
                .with_context(|| format!("removing {}", git_dir.display()))?;
        }
        let format = git(top, &["rev-parse", "--show-object-format"])?;
        let format = format!("--object-format={format}");
        git(dir, &["init", "-q", "--bare", &format, SCRATCH_DIR])?;
        let scratch = Scratch {
            top: top.to_owned(),
            git_dir,
        };

        // Read the repository's objects in place, without copying them.
        let objects = top.join(git(top, &["rev-parse", "--git-path", "objects"])?);
        fs::write(
            scratch.git_dir.join("objects/info/alternates"),
            format!("{}\n", objects.display()),
        )?;
        // Start from a copy of the repository's index, so `git add` only
        // reads the files changed since it was written.
        let index = top.join(git(top, &["rev-parse", "--git-path", "index"])?);
        if index.is_file() {
            fs::copy(&index, scratch.index())
                .with_context(|| format!("copying {}", index.display()))?;
        }
        Ok(scratch)
    }

    fn index(&self) -> PathBuf {
        self.git_dir.join("index")
    }

    /// Run git in the working tree, as the repository but with this index
    /// and object store.
    fn env(&self, cmd: &mut Command) {
        cmd.env("GIT_INDEX_FILE", self.index())
            .env("GIT_OBJECT_DIRECTORY", self.git_dir.join("objects"));
    }

    /// The tree of every file in the working tree that git does not ignore,
    /// apart from `exclude`.
    fn write_tree(&self, exclude: &Path) -> Result<String> {
        let mut add = vec!["add", "--all", "--", "."];
        let pathspec = exclude_pathspec(&self.top, exclude)?;
        add.extend(pathspec.as_deref());
        git_with(&self.top, &add, |c| self.env(c))?;
        git_with(&self.top, &["write-tree"], |c| self.env(c))
    }

    /// A commit of `tree`, on `HEAD` if `on_head`, else with no parent.
    fn commit(&self, tree: &str, on_head: bool) -> Result<String> {
        let message = message(&self.top);
        let mut args = vec!["commit-tree", tree, "-m", &message];
        if on_head {
            args.extend(["-p", "HEAD"]);
        }
        git_with(&self.top, &args, |c| {
            self.env(c);
            // A fixed author and time, so the same tree gives the same commit.
            for who in ["AUTHOR", "COMMITTER"] {
                c.env(format!("GIT_{who}_NAME"), "doris")
                    .env(format!("GIT_{who}_EMAIL"), "doris@localhost")
                    .env(format!("GIT_{who}_DATE"), "@0 +0000");
            }
        })
        .context("making the snapshot's commit; does the repository have a commit yet?")
    }

    /// Write a bundle of what `commit` has that `base`, if given, doesn't to
    /// `path`.
    fn bundle(&self, commit: &str, base: Option<&str>, path: &Path) -> Result<()> {
        // `git bundle` only bundles a commit a ref names; the ref is made
        // here, where the repository can't see it.
        git(&self.git_dir, &["update-ref", BUNDLE_REF, commit])?;
        let not_base = base.map(|b| format!("^{b}"));
        let mut args: Vec<&OsStr> = vec![
            "bundle".as_ref(),
            "create".as_ref(),
            "-q".as_ref(),
            path.as_os_str(),
            BUNDLE_REF.as_ref(),
        ];
        args.extend(not_base.as_deref().map(OsStr::new));
        git(&self.git_dir, &args)?;
        Ok(())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.git_dir);
    }
}

/// The pathspec that leaves `exclude` out of `git add`, if one is needed.
fn exclude_pathspec(top: &Path, exclude: &Path) -> Result<Option<String>> {
    let exclude = std::path::absolute(exclude)?;
    // Outside the working tree, `git add` never sees it.
    let Ok(rel) = exclude.strip_prefix(top) else {
        return Ok(None);
    };
    let rel = rel.to_string_lossy();
    // Excluding a path git already ignores is an error to `git add`.
    let ignored = git(top, &["check-ignore", "-q", &rel]).is_ok();
    Ok((!ignored).then(|| format!(":(exclude,top){rel}")))
}

/// The snapshot commit's message: the branch and commit it was taken on, as
/// a snapshot with no parent doesn't say. No time, so it stays repeatable.
fn message(top: &Path) -> String {
    let branch = git(top, &["symbolic-ref", "--short", "-q", "HEAD"])
        .unwrap_or_else(|_| "a detached HEAD".to_owned());
    match git(top, &["rev-parse", "--short", "HEAD"]) {
        Ok(head) => format!("doris snapshot of the working tree on {branch} at {head}"),
        Err(_) => format!("doris snapshot of the working tree on {branch}"),
    }
}

/// What `git ARGS`, run in `dir`, writes to stdout, trimmed.
fn git<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<String> {
    git_with(dir, args, |_| {})
}

/// As `git`, with `setup` given the command first, such as to set its
/// environment.
fn git_with<S: AsRef<OsStr>>(
    dir: &Path,
    args: &[S],
    setup: impl FnOnce(&mut Command),
) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    setup(&mut cmd);
    let shown = || {
        let args: Vec<_> = args.iter().map(|a| a.as_ref().to_string_lossy()).collect();
        format!("git {}", args.join(" "))
    };
    let out = cmd
        .output()
        .with_context(|| format!("running {}", shown()))?;
    if !out.status.success() {
        bail!(
            "{} failed: {}",
            shown(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("doris-snapshot-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `git ARGS` in `dir`, as a person who has set who they are.
    fn run(dir: &Path, args: &[&str]) -> String {
        let mut all = vec!["-c", "user.name=t", "-c", "user.email=t@t"];
        all.extend(args);
        git(dir, &all).unwrap()
    }

    fn put(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// An upstream with two commits, and a clone of it to work in.
    fn repos(root: &Path) -> (PathBuf, PathBuf) {
        let (up, dev) = (root.join("up"), root.join("dev"));
        fs::create_dir_all(&up).unwrap();
        run(&up, &["init", "-q", "-b", "main"]);
        put(&up, ".gitignore", "scratch/\n*.o\n");
        put(&up, "a.txt", "a\n");
        run(&up, &["add", "-A"]);
        run(&up, &["commit", "-q", "-m", "one"]);
        put(&up, "b.txt", "b\n");
        run(&up, &["add", "-A"]);
        run(&up, &["commit", "-q", "-m", "two"]);
        run(root, &["clone", "-q", "up", "dev"]);
        (up, dev)
    }

    /// `repos`, with a local commit, a change to a tracked file, a staged
    /// file, an untracked one, and files git or doris would leave out.
    fn changed(root: &Path) -> (PathBuf, PathBuf) {
        let (up, dev) = repos(root);
        put(&dev, "c.txt", "c\n");
        run(&dev, &["add", "c.txt"]);
        run(&dev, &["commit", "-q", "-m", "local"]);
        put(&dev, "a.txt", "a changed\n");
        put(&dev, "staged.txt", "staged\n");
        run(&dev, &["add", "staged.txt"]);
        put(&dev, "new/untracked.txt", "new\n");
        put(&dev, "x.o", "ignored\n");
        put(&dev, "work/doris/old.txt", "doris's own\n");
        (up, dev)
    }

    /// A snapshot of `dev` against `base`, leaving out `work/doris`.
    fn snapshot(dev: &Path, base: Option<&str>, out: &Path) -> Snapshot {
        take(dev, base, &dev.join("work/doris"), out).unwrap()
    }

    /// Fetch the bundle in `out` into `board` and check out `snap`.
    fn check_out(board: &Path, out: &Path, snap: &Snapshot) {
        let bundle = out.join(BUNDLE_FILE);
        let bundle = bundle.to_str().unwrap();
        run(board, &["bundle", "verify", "-q", bundle]);
        run(board, &["fetch", "-q", bundle, BUNDLE_REF]);
        run(board, &["checkout", "-q", &snap.commit]);
    }

    /// That `board` has the files of `changed`'s working tree.
    fn assert_has_the_working_tree(board: &Path) {
        let read = |rel: &str| fs::read_to_string(board.join(rel)).ok();
        assert_eq!(read("a.txt").as_deref(), Some("a changed\n"));
        assert_eq!(read("b.txt").as_deref(), Some("b\n"));
        assert_eq!(read("c.txt").as_deref(), Some("c\n"));
        assert_eq!(read("staged.txt").as_deref(), Some("staged\n"));
        assert_eq!(read("new/untracked.txt").as_deref(), Some("new\n"));
        assert_eq!(read("x.o"), None);
        assert_eq!(read("work/doris/old.txt"), None);
    }

    /// Everything that says what state a repository is in.
    fn state(dir: &Path) -> String {
        [
            run(dir, &["status", "--porcelain", "--untracked-files=all"]),
            run(dir, &["for-each-ref"]),
            run(dir, &["rev-parse", "HEAD"]),
            run(dir, &["ls-files", "--stage"]),
            run(dir, &["count-objects", "-v"]),
        ]
        .join("\n")
    }

    #[test]
    fn a_clone_of_the_base_can_check_out_the_snapshot() {
        let root = tmp("clone");
        let (_, dev) = changed(&root);
        let out = root.join("out");
        let snap = snapshot(&dev, Some("origin/main"), &out);

        run(&root, &["clone", "-q", "up", "board"]);
        let board = root.join("board");
        check_out(&board, &out, &snap);
        assert_has_the_working_tree(&board);
        let head = run(&dev, &["rev-parse", "--short", "HEAD"]);
        assert_eq!(
            run(&board, &["log", "-1", "--format=%s"]),
            format!("doris snapshot of the working tree on main at {head}")
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn without_a_base_an_empty_repository_can_check_out_the_snapshot() {
        let root = tmp("nobase");
        let (_, dev) = changed(&root);
        let out = root.join("out");
        let snap = snapshot(&dev, None, &out);
        assert_eq!(snap.base, None);

        let board = root.join("board");
        fs::create_dir_all(&board).unwrap();
        run(&board, &["init", "-q"]);
        check_out(&board, &out, &snap);
        assert_has_the_working_tree(&board);
        // The tree alone: none of `HEAD`'s history came with it.
        assert_eq!(run(&board, &["rev-list", "--count", "HEAD"]), "1");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn taking_a_snapshot_leaves_the_repository_as_it_was() {
        let root = tmp("unchanged");
        let (_, dev) = changed(&root);
        let before = state(&dev);
        let out = root.join("out");
        let snap = snapshot(&dev, Some("origin/main"), &out);

        assert_eq!(state(&dev), before);
        // Not even the commit's objects are left in it.
        assert!(git(&dev, &["cat-file", "-e", &snap.commit]).is_err());
        assert!(!out.join(SCRATCH_DIR).exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_same_tree_on_the_same_head_is_the_same_commit() {
        let root = tmp("same");
        let (_, dev) = changed(&root);
        let one = snapshot(&dev, Some("origin/main"), &root.join("one"));
        let two = snapshot(&dev, Some("origin/main"), &root.join("two"));
        assert_eq!(one.commit, two.commit);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_record_says_what_the_bundle_is() {
        let root = tmp("record");
        let (up, dev) = changed(&root);
        let out = root.join("out");
        let snap = snapshot(&dev, Some("origin/main"), &out);

        assert_eq!(snap.base, Some(run(&up, &["rev-parse", "HEAD"])));
        assert_eq!(
            snap.bytes,
            fs::metadata(out.join(BUNDLE_FILE)).unwrap().len()
        );
        let recorded: Snapshot =
            serde_json::from_slice(&fs::read(out.join(SNAPSHOT_FILE)).unwrap()).unwrap();
        assert_eq!(recorded, snap);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn leaving_out_a_path_git_ignores_already_is_no_error() {
        let root = tmp("ignored");
        let (_, dev) = repos(&root);
        put(&dev, "scratch/doris/old.txt", "doris's own\n");
        take(
            &dev,
            Some("origin/main"),
            &dev.join("scratch/doris"),
            &root.join("out"),
        )
        .unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_base_that_is_not_there_is_named() {
        let root = tmp("base");
        let (_, dev) = repos(&root);
        let e = take(
            &dev,
            Some("upstream/nope"),
            &dev.join("scratch"),
            &root.join("out"),
        )
        .unwrap_err();
        assert!(
            format!("{e:#}").contains("the base, `upstream/nope`"),
            "{e:#}"
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
