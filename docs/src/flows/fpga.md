<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# FPGA

The FPGA flow runs a design's tests on an FPGA board, from the developer's working tree, without a CI system or a pull request in between. Uncommitted and untracked changes are run as they are.

The board can be connected to the machine doris runs on, or be elsewhere and reached through a backend: see [Remote boards](#remote-boards).

```sh
doris plan fpga            # the jobs and their steps
doris run fpga             # every design with an FPGA config
doris run fpga top_earlgrey
doris report fpga          # write the report pages again
```

## The steps

| Step       | In this flow                                                           | Produces                           |
| ---------- | ---------------------------------------------------------------------- | ---------------------------------- |
| `run`      | Runs the project's `command` on a board connected to this machine      | `results/`                         |
| `snapshot` | Remote only: records the working tree as a commit, in a bundle         | `snapshot.bundle`, `snapshot.json` |
| `script`   | Remote only: a job directory of the bundle and the script that runs it | `run.sh`, `snapshot.bundle`        |
| `submit`   | Remote only: hands the job directory to the backend                    | `results/`                         |

There is one job per design, `fpga/<design>@<board>`, in `scratch/doris/fpga/<design>@<board>/`.

### `run`

The step runs the config's `command` from the repository's root, so it sees the working tree as it is. doris doesn't know how a project's tests are built or loaded onto a board: the command does that. Its exit code is the verdict: the step passes if it exits with 0, and fails with any other code.

The command's arguments can use two placeholders:

| Placeholder | Is                                                       |
| ----------- | -------------------------------------------------------- |
| `{board}`   | The config's `board`                                     |
| `{results}` | A directory for the command's results, such as JUnit XML |

A program given as a path, such as `ci/scripts/fpga.sh`, is the repository's: doris checks it is there before the run starts. A program given by name, such as `bazel`, is looked for on `PATH`.

The step is volatile: it runs every time and is never cached, because doris can't see what the command reads, so it can't tell when an earlier result still holds.

## Remote boards

With a `remote` key, the job runs on a board elsewhere. The working tree goes there as a snapshot, so uncommitted changes are run without being committed or pushed anywhere.

### `snapshot`

The step writes the working tree into a commit: tracked files as they are on disk, staged or not, and untracked files git does not ignore. doris's own scratch directory is left out. Nothing in the repository changes: the commit is made in a scratch repository of the step's own, which is deleted afterwards. The commit's message names the branch and commit it was taken on.

With a `remote.base`, the commit's parent is `HEAD`, and the bundle holds only what it has beyond what `HEAD` has in common with the base: usually a few kilobytes. Without one, the commit has no parent and the bundle holds the whole tree, for a host that has nothing of the repository. The same tree on the same `HEAD` gives the same commit, because its author and time are fixed.

### `script` and `submit`

`script` makes the job directory: the bundle, and `run.sh`, which on the board's host:

1. fetches the base, if there is one, from the first of `remote.fetch` that has it;
2. fetches the bundle and checks the snapshot out;
3. runs the project's `command` in it, with `{results}` a `results/` directory beside the script;
4. exits with the command's exit code, or 125 if it couldn't check the snapshot out.

`submit` runs the backend's command, `remote.submit`, with these placeholders:

| Placeholder | Is                                                  |
| ----------- | --------------------------------------------------- |
| `{board}`   | The config's `board`                                |
| `{job}`     | The job directory                                   |
| `{results}` | Where the backend copies the script's `results/` to |

A backend's command:

- runs `sh run.sh` in a copy of `{job}`, on a host with a `{board}` board;
- shows the script's output as it runs;
- copies the copy's `results/` back to `{results}`;
- exits with the script's exit code, which is the step's verdict, as for `run`.

How it does so, and how it finds and holds a board, is up to the backend.

## What the config file controls

The flow reads `fpga.hjson` (schema `dv/fpga/1`) next to or below the design file. A design needs no `core` for it.

| Key             | Effect                                                                                                  |
| --------------- | ------------------------------------------------------------------------------------------------------- |
| `board`         | The kind of board, such as `cw340`. It follows `@` in the job's ID. Letters, digits, `-`, `_` and `.`   |
| `command`       | The program that runs the tests, and its arguments, with the placeholders above                         |
| `remote.submit` | The backend's command, and its arguments, with the placeholders above                                   |
| `remote.base`   | A commit the board's host can fetch, such as `upstream/main`. Resolved when the snapshot is taken       |
| `remote.fetch`  | Where the board's host fetches the base from, tried in order: a path or a URL. Needed with a base       |
| `resources`     | What each step holds from the resource pools (see [Resource pools](../running/index.md#resource-pools)) |
| `tags`          | Labels for the design's FPGA jobs, added to the design file's                                           |

```hjson
{
  schema: dv/fpga/1
  board: cw340
  command: ["ci/scripts/fpga.sh", "{board}", "{results}"]
  remote: {
    submit: ["fpga-claim", "--board", "{board}", "{job}", "{results}"]
    base: upstream/main
    fetch: ["/mnt/git-mirrors/lowRISC/opentitan.git", "https://github.com/lowRISC/opentitan.git"]
  }
}
```

The flow has no roles: it runs no tool of doris's.

## Results

`result.json` (schema `dv/fpga-result/1`) has the [common fields](../running/results.md), the `board`, and for a remote run, `snapshot`: the `commit`, the `base` commit if there was one, and the bundle's size in `bytes`, if the snapshot step passed.
