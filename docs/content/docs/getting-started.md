---
title: Getting Started
linkTitle: Getting Started
description: Build the SpinDuck CLI and run a corpus compile check.
icon: fa-solid fa-rocket
weight: 10
---

## Environment and build {#build}

Build from `spinduck/` with stable Rust. The repository provides its dependency cache:

```bash
cd spinduck
export CARGO_HOME=../.cargo-home
cargo build --features cli
./target/debug/spinduck version
```

`--features gauss` adds the GaussDB connector. The engine pins DuckDB 1.5.5 (`duckdb` crate `=1.10505.0`, bundled and statically linked).

## Compile check {#compile}

The in-repository corpus is reproducible immediately:

```bash
./target/debug/spinduck compile ../golden/case_corpus_purchase/sql
```

The 136-file exam baseline lives in the private `lib/fastaas` submodule and requires separate initialization plus access permission. It is not part of a normal clone.

## Data path {#data}

GaussDB data is materialized read-only into DuckDB and written back after processing. Credentials use `SPINDUCK_OG_*` environment variables and never appear on the command line.

## Documentation site {#docs-site}

This directory is the Hugo / Oink site, matching the sibling projects: Hugo 0.171.0, Go 1.27.4, and Oink v1.8.0.

```bash
cd docs
go mod download
hugo server
hugo --cleanDestinationDir --gc --minify
```

`go mod download` and a full build require network access to the Go module proxy.
