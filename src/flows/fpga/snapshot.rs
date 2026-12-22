// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

//! The snapshot: the working tree as a commit, and a bundle of what it has
//! that a base commit has not. Uncommitted and untracked files are in it;
//! ignored ones are not. Nothing in the repository changes: no ref, nor the
//! index, nor the working tree.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// The bundle, in the snapshot step's directory.
pub const BUNDLE_FILE: &str = "snapshot.bundle";
/// What the snapshot is, in the snapshot step's directory.
pub const SNAPSHOT_FILE: &str = "snapshot.json";
/// The ref the bundle names its commit by. Fetching it from the bundle needs
/// no such ref in the repository it came from.
pub const BUNDLE_REF: &str = "refs/doris/snapshot";

/// A snapshot of the working tree, as the snapshot step records it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// The commit of the working tree, whose parent is `HEAD`. The same
    /// tree on the same `HEAD` is the same commit.
    pub commit: String,
    /// The merge-base of `HEAD` and the config's `base`: the commit the
    /// bundle needs to be fetched into a repository.
    pub base: String,
    /// The bundle's size.
    pub bytes: u64,
}

/// Take a snapshot of the working tree of the repository at `root`, leaving
/// out `exclude`, and write the bundle and what it is into `dir`. The bundle
/// holds the snapshot less what `base` and `HEAD` have in common.
pub fn take(root: &Path, base: &str, exclude: &Path, dir: &Path) -> Result<Snapshot> {
    let top = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?);
    let dir = std::path::absolute(dir)?;
    fs::create_dir_all(&dir)?;

    // The tree is written through an index of the snapshot's own. It starts
    // as a copy of the repository's, so git reads only the files that
    // changed since that was written.
    let index = dir.join("index");
    let own = top.join(git(&top, &["rev-parse", "--git-path", "index"])?);
    if own.is_file() {
        fs::copy(&own, &index).with_context(|| format!("copying {}", own.display()))?;
    }
    let mut add = vec![
        "add".to_owned(),
        "--all".to_owned(),
        "--".to_owned(),
        ".".to_owned(),
    ];
    // Excluding a path git ignores already is an error to `git add`.
    if let Ok(rel) = std::path::absolute(exclude)?.strip_prefix(&top) {
        let rel = rel.to_string_lossy();
        if git(&top, &["check-ignore", "-q", &rel]).is_err() {
            add.push(format!(":(exclude,top){rel}"));
        }
    }
    let with_index = |args: &[String]| {
        git_with(&top, args, |c| {
            c.env("GIT_INDEX_FILE", &index);
        })
    };
    with_index(&add)?;
    let tree = with_index(&["write-tree".to_owned()])?;
    fs::remove_file(&index)?;

    // A fixed author and time, so the commit is named by its tree and
    // parent alone.
    let commit = git_with(
        &top,
        &["commit-tree", &tree, "-p", "HEAD", "-m", "doris snapshot"],
        |c| {
            for who in ["AUTHOR", "COMMITTER"] {
                c.env(format!("GIT_{who}_NAME"), "doris")
                    .env(format!("GIT_{who}_EMAIL"), "doris@localhost")
                    .env(format!("GIT_{who}_DATE"), "@0 +0000");
            }
        },
    )
    .context("making the snapshot's commit; does the repository have a commit yet?")?;
    let common = git(&top, &["merge-base", "HEAD", base])
        .with_context(|| format!("finding what `HEAD` and the base, `{base}`, have in common"))?;

    let bundle = dir.join(BUNDLE_FILE);
    write_bundle(&top, &commit, &common, &bundle)?;
    let snapshot = Snapshot {
        commit,
        base: common,
        bytes: fs::metadata(&bundle)?.len(),
    };
    crate::tree::write_atomic(
        &dir.join(SNAPSHOT_FILE),
        serde_json::to_string_pretty(&snapshot)? + "\n",
    )?;
    Ok(snapshot)
}

/// Write a bundle of `commit` less what `base` has, naming `commit` as
/// `BUNDLE_REF`. It is what `git bundle create` writes, which can only name
/// a commit by a ref the repository has.
fn write_bundle(top: &Path, commit: &str, base: &str, path: &Path) -> Result<()> {
    let header = match git(top, &["rev-parse", "--show-object-format"])?.as_str() {
        "sha1" => "# v2 git bundle\n".to_owned(),
        format => format!("# v3 git bundle\n@object-format={format}\n"),
    };
    let mut file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    write!(file, "{header}-{base}\n{commit} {BUNDLE_REF}\n\n")?;
    file.flush()?;
    // A thin pack, as a bundle has: its deltas may be against objects of
    // `base`, which whoever fetches it has.
    let mut child = Command::new("git")
        .arg("-C")
        .arg(top)
        .args([
            "pack-objects",
            "--revs",
            "--stdout",
            "--thin",
            "--delta-base-offset",
            "-q",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::from(file))
        .stderr(Stdio::piped())
        .spawn()
        .context("running git pack-objects")?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(format!("{commit}\n^{base}\n").as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "git pack-objects failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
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

    /// Everything that says what state a repository is in.
    fn state(dir: &Path) -> String {
        [
            run(dir, &["status", "--porcelain", "--untracked-files=all"]),
            run(dir, &["for-each-ref"]),
            run(dir, &["rev-parse", "HEAD"]),
            run(dir, &["ls-files", "--stage"]),
        ]
        .join("\n")
    }

    #[test]
    fn a_snapshot_has_the_working_tree_and_changes_nothing() {
        let root = tmp("tree");
        let (up, dev) = repos(&root);
        // A local commit, a change to a tracked file, a staged file, an
        // untracked one, and files git or doris would leave out.
        put(&dev, "c.txt", "c\n");
        run(&dev, &["add", "c.txt"]);
        run(&dev, &["commit", "-q", "-m", "local"]);
        put(&dev, "a.txt", "a changed\n");
        put(&dev, "staged.txt", "staged\n");
        run(&dev, &["add", "staged.txt"]);
        put(&dev, "new/untracked.txt", "new\n");
        put(&dev, "x.o", "ignored\n");
        put(&dev, "work/doris/old.txt", "doris's own\n");
        let before = state(&dev);

        let out = root.join("out");
        let snap = take(&dev, "origin/main", &dev.join("work/doris"), &out).unwrap();
        assert_eq!(state(&dev), before);
        assert_eq!(snap.base, run(&up, &["rev-parse", "HEAD"]));
        assert_eq!(
            snap.bytes,
            fs::metadata(out.join(BUNDLE_FILE)).unwrap().len()
        );
        assert!(!out.join("index").exists());
        let recorded: Snapshot =
            serde_json::from_slice(&fs::read(out.join(SNAPSHOT_FILE)).unwrap()).unwrap();
        assert_eq!(recorded, snap);

        // The same tree on the same HEAD is the same commit.
        let again = take(
            &dev,
            "origin/main",
            &dev.join("work/doris"),
            &root.join("again"),
        )
        .unwrap();
        assert_eq!(again.commit, snap.commit);

        // doris's directory is usually ignored already, which `git add`
        // refuses to be told to exclude.
        put(&dev, "scratch/doris/old.txt", "doris's own\n");
        let ignored = root.join("ignored");
        take(&dev, "origin/main", &dev.join("scratch/doris"), &ignored).unwrap();

        // A clone of the upstream alone can fetch it and check it out.
        run(&root, &["clone", "-q", "up", "board"]);
        let board = root.join("board");
        let bundle = out.join(BUNDLE_FILE);
        run(
            &board,
            &["fetch", "-q", bundle.to_str().unwrap(), BUNDLE_REF],
        );
        run(&board, &["checkout", "-q", &snap.commit]);
        let read = |rel: &str| fs::read_to_string(board.join(rel)).ok();
        assert_eq!(read("a.txt").as_deref(), Some("a changed\n"));
        assert_eq!(read("c.txt").as_deref(), Some("c\n"));
        assert_eq!(read("staged.txt").as_deref(), Some("staged\n"));
        assert_eq!(read("new/untracked.txt").as_deref(), Some("new\n"));
        assert_eq!(read("x.o"), None);
        assert_eq!(read("work/doris/old.txt"), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_base_that_is_not_there_is_named() {
        let root = tmp("base");
        let (_, dev) = repos(&root);
        let e = take(
            &dev,
            "upstream/nope",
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
