<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# FPGA

The FPGA flow runs a design's tests on an FPGA board, from the developer's working tree, without a CI system or a pull request in between. Uncommitted and untracked changes are run as they are.

**Built so far:** the `snapshot` step. Running the tests on a board, through a backend a site supplies, is not built yet.

```sh
doris plan fpga            # the jobs and their steps
doris run fpga             # every design with an FPGA config
doris run fpga top_earlgrey
doris report fpga          # write the report pages again
```

## The steps

| Step       | In this flow                                                                                    | Produces                           |
| ---------- | ----------------------------------------------------------------------------------------------- | ---------------------------------- |
| `snapshot` | Records the working tree as a commit, and bundles what it has that the config's `base` does not | `snapshot.bundle`, `snapshot.json` |

There is one job per design, `fpga/<design>@<board>`, in `scratch/doris/fpga/<design>@<board>/`.

### `snapshot`

The step writes the working tree into a commit whose parent is `HEAD`: tracked files as they are on disk, staged or not, and untracked files git does not ignore. doris's own scratch directory is left out. Nothing in the repository changes: the commit is made through an index of the step's own, and no ref names it.

The bundle, `snapshot.bundle`, holds that commit less what `HEAD` has in common with `base`: the developer's local commits and the snapshot, usually a few kilobytes. A clone that has the base can fetch it and check out the snapshot:

```sh
git fetch snapshot.bundle refs/doris/snapshot
git checkout FETCH_HEAD
```

`snapshot.json` records the commit, the base commit, and the bundle's size.

The step is volatile: it reads the whole working tree, so it runs every time and nothing downstream of it is cached. The same tree on the same `HEAD` gives the same commit, because the commit's author and time are fixed.

## What the config file controls

The flow reads `fpga.hjson` (schema `dv/fpga/1`) next to or below the design file. A design needs no `core` for it.

| Key         | Effect                                                                                                                                                               |
| ----------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `board`     | The kind of board, such as `cw340`. It follows `@` in the job's ID. Letters, digits, `-`, `_` and `.`                                                                |
| `base`      | A commit the board's host has without the developer's changes, such as `upstream/main`. The bundle holds what the working tree has beyond its merge-base with `HEAD` |
| `resources` | What each step holds from the resource pools (see [Resource pools](../running/index.md#resource-pools))                                                              |
| `tags`      | Labels for the design's FPGA jobs, added to the design file's                                                                                                        |

```hjson
{
  schema: dv/fpga/1
  board: cw340
  base: upstream/main
}
```

The flow has no roles: it runs no tool of doris's.

## Results

`result.json` (schema `dv/fpga-result/1`) has the [common fields](../running/results.md), the `board`, and `snapshot`: the `commit`, the `base` commit and the bundle's size in `bytes`, if the snapshot step passed.
