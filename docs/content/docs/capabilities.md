---
title: Capabilities and Limits
linkTitle: Capabilities and Limits
description: Verified capabilities, explicit unfinished work, and the current release scope.
icon: fa-solid fa-list-check
weight: 20
---

Status as of release `v0.4.0` (and the `main` branch after it). Detailed evidence is in `docs/validation.md` (V1–V61).

## Implemented {#implemented}

- **Procedural core**: PL compilation, expressions, static cursors, exceptions, procedure/function/package bodies, and inter-routine calls. SQL rewrite rules are data in `config/rewrite-rules.toml`; `rules probe` anchors DuckDB 1.5.5.
- **Dynamic SQL**: `EXECUTE IMMEDIATE` with static text and with runtime concatenation share one parse/rewrite pipeline (the old whole-sale rejection `ENG-0062` was withdrawn on 2025-11-05). `USING` binds are not implemented (`ENG-0058`).
- **SQL-context calls**: expression-level functions lower to kernel macros (path ③, milestone M6.5); registered routines lower through cached parameter tuples (path ②, `sqlfn`, V15/V21.3). Only path ① (a Rust scalar UDF) is deferred.
- **Compile-time SQL gates**: Gate 1A/1B and Gate 2A/2B check routine IR, references and columns, top-level DDL, and stub prepare. 1B and 2B cover routines reachable from the entry chain.
- **Project-level compile**: `compile --dir` embeds `codeweb v0.9.11` in-process to compute the closure, writes run plans, and writes the snapshot with `--sync-manifest`.
- **Execution and optimization**: `batch` runs `.sdsh` multi-command scripts in one process. Set-oriented rewriting (V2/V3/V3.1), `--loop-parallel`, and a fallback lookup cache are in place. External general-corpus coverage is still narrow: in the 80-probe gap report, 0 of the paper and benchmark cases convert (the 6 `Converted` probes are calibration probes and the repository's own fixtures).
- **Materialization (GaussDB → DuckDB)**: the default is the `COPY STREAM` fast path. A failure before rows are loaded falls back automatically to 500-row batched `INSERT`. Multiple tables materialize in parallel, and the row count is cross-checked against the CSV row count.
- **Write-back (DuckDB → GaussDB)**: `sync` has three modes (`append`, `slice`, `upsert`) with pre-flight guards G1 (schema drift), G2 (slice bounds), G3 (upsert key), and G4 (unique index on the target key). Append and slice use `copy_in` (COPY FROM STDIN).
- **Observability and persistence**: `call --trace` provides text/jsonl audit logs; routine sources persist in `spinduck_routines`.
- **Corpus evidence**: the exam baseline records 136/136 files compiled (54 routines). The full `exam` tree is 182/187; the remainder fails explicitly.
- **CLI**: 12 subcommands (`version`, `help`, `compile`, `rules probe`, `explain`, `materialize`, `sync`, `deploy`, `query`, `compare`, `batch`, `call`).
- **Dependencies**: SpinDuck depends on `ogsql-parser`, `gaussdb` (`rust-opengauss`), and `codeweb`. It has no dependency on `CodeRoughcollie`.

## Unfinished and known limits {#unfinished}

- `RETURN NEXT`, `PIPE ROW`, collection-element assignment, and parameterized cursor calls are rejected at compile time. Collection-element reads still fail later at runtime (`KERNEL-0010`).
- Unregistered procedural calls in SQL context, and the deferred UDF path ①, produce an explicit catalog error instead of silent degradation.
- **GaussDB connection**: TLS is not supported. The connector is hard-coded to `NoTls`, so instances that require `sslmode=require` cannot be reached.
- **Destructive-operation gates are not implemented** (`ALLOW_SCHEMA_DROP` / `ALLOW_SHADOW_CREATE`, see `docs/runbook-real-gaussdb.md`). Treat "read-only against a real instance" as an operator discipline.
- Materialization and write-back have been validated against the openGauss 5.0.0 container and a loopback fixture. End-to-end reconciliation on a real GaussDB instance and evidence at the tens-of-millions-of-rows scale are **not** closed.
- Open issues: `#20` (documentation corrections from PR #14 review), `#21` (COPY STREAM boundary items), and `#40` (the runtime snapshot writes relative paths under a relative `--dir`).
- **Release scope**: `v0.4.0` ships Linux x86_64, Linux aarch64 (glibc ≥ 2.28; binary symbol ceiling 2.28), and Windows x86_64 only (3 of 6 matrix targets). macOS (two architectures) and Windows 7 have no release job. Release builds use `--features cli,gauss` (since `v0.1.5`).
- The Windows x86_64 artifact is not self-contained; the target needs the VC++ 2015–2022 x64 runtime.
- Current golden baselines come from openGauss 5.0.0. Differences when a GaussDB instance is unavailable are recorded in `docs/validation.md` V10.
