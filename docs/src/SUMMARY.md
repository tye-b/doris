<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# Summary

[Introduction](index.md)

# User guide

- [Getting started](getting-started.md)
- [Configuration](configuration.md)
- [Repos without doris config](compat.md)
- [Running flows](running/index.md)
  - [The cache](running/cache.md)
  - [Cleaning the cache](running/gc.md)
  - [Settings](running/settings.md)
  - [Results and reports](running/results.md)
- [Flows](flows/index.md)
  - [TestRIG](flows/testrig.md)
  - [Lint](flows/lint.md)
  - [CDC and RDC](flows/crossing.md)
  - [FPGA](flows/fpga.md)
- [Steps](steps/index.md)
  - [filelist](steps/filelist.md)
  - [flatten](steps/flatten.md)
  - [instrument](steps/instrument.md)
  - [model](steps/model.md)
  - [engine](steps/engine.md)
  - [build](steps/build.md)
  - [run](steps/run.md)
  - [coverage](steps/coverage.md)
  - [lint](steps/lint.md)
  - [script](steps/script.md)
  - [cdc and rdc](steps/crossing.md)
- [Troubleshooting](troubleshooting.md)

# Reference

- [Command line](reference/cli.md)
- [Glossary](reference/glossary.md)

# Design and development

- [Architecture](architecture/index.md)
  - [Config and the repo model](architecture/repo.md)
  - [Flows and tools](architecture/tools.md)
  - [Tool plugins](architecture/plugins.md)
  - [Steps and execution](architecture/steps.md)
  - [Cache and results](architecture/storage.md)
- [Developer guide](development/index.md)
  - [Code layout](development/architecture.md)
  - [Adding tools and flows](development/extending.md)
  - [Writing documentation](development/docs.md)
  - [API documentation](development/api.md)
- [Roadmap](roadmap/index.md)
  - [Flows](roadmap/flows.md)
  - [Configuration](roadmap/configuration.md)
  - [Selecting and filtering jobs](roadmap/selection.md)
  - [Vendored IP](roadmap/vendoring.md)
  - [Settings](roadmap/settings.md)
  - [Tool capabilities](roadmap/tools.md)
  - [Step model](roadmap/steps.md)
  - [Profiling resources](roadmap/profiling.md)
  - [Cache](roadmap/cache.md)
  - [Results](roadmap/results.md)
  - [Scheduling and remote execution](roadmap/launchers.md)
