---
title: Getting Started
linkTitle: Getting Started
description: Build the SpinDuck CLI, run a corpus compile check, and learn the subcommands.
icon: fa-solid fa-rocket
weight: 10
---

## Install or build {#build}

Prebuilt binaries for `v0.4.0` are attached to the GitHub Release (Linux x86_64, Linux aarch64, Windows x86_64; see [Capabilities and Limits]({{< relref "capabilities" >}})). They are built with `--features cli,gauss`.

To build from source, initialize the parser submodule first (it is a path dependency), then use stable Rust from `spinduck/`:

```bash
git submodule update --init lib/ogsql-parser
cd spinduck
cargo build --features cli
./target/debug/spinduck version
```

`--features gauss` adds the GaussDB connector (git dependency `rust-opengauss`, pinned by `rev`). The engine pins DuckDB 1.5.5 (`duckdb` crate `=1.10505.0`, bundled and statically linked). `codeweb v0.9.11` is embedded in-process, so no external `codeweb` CLI is needed.

## Subcommands {#subcommands}

`spinduck` has 12 subcommands (see `spinduck/src/cli/args/mod.rs`): `version`, `help`, `compile`, `rules probe`, `explain`, `materialize`, `sync`, `deploy`, `query`, `compare`, `batch`, `call`.

## Compile check {#compile}

The in-repository corpus is reproducible immediately:

```bash
./target/debug/spinduck compile ../golden/case_corpus_purchase/sql
```

The 136-file exam baseline lives in the private `lib/fastaas` submodule and requires separate initialization plus access permission. It is not part of a normal clone.

## Data path {#data}

GaussDB data is materialized into DuckDB (`materialize`), processed by the engine, and optionally written back (`sync`). Credentials use `SPINDUCK_OG_*` environment variables and never appear on the command line. The connection is plaintext today (`NoTls`). See [Capabilities and Limits]({{< relref "capabilities" >}}) for the materialization channel, the write-back modes, and what is not verified on a real GaussDB instance.

## Documentation site {#docs-site}

This directory is the Hugo / Oink site, matching the sibling projects: Hugo 0.171.0, Go 1.27.4, and Oink v1.8.0.

```bash
cd docs
go mod download
hugo server
hugo --cleanDestinationDir --gc --minify
```

`go mod download` and a full build require network access to the Go module proxy.
