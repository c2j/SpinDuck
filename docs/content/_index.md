---
title: SpinDuck
description: An execution engine that runs GaussDB / openGauss stored procedures on DuckDB.
---

SpinDuck is a stored-procedure execution engine, not an SQL dialect translator. It parses procedure bodies with `ogsql-parser`, compiles them to an internal IR, and interprets control flow, variables, cursors, and exceptions in Rust. SQL statements are sent to the DuckDB kernel (pinned to DuckDB 1.5.5).

The latest published release is `v0.4.0`. The prebuilt CLI covers Linux x86_64, Linux aarch64 (glibc ≥ 2.28; binary symbol ceiling 2.28), and Windows x86_64 only (3 of the 6 targets in the platform matrix); macOS and Windows 7 have no release job yet.

Architecture, validation evidence, and engineering rules remain in `docs/architecture.md`, `docs/validation.md`, and `AGENTS.md`. This site only summarizes facts established there, including the known limits.

Start with [Getting started]({{< relref "docs/getting-started" >}}), then read [Capabilities and Limits]({{< relref "docs/capabilities" >}}).
