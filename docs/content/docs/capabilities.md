---
title: Capabilities and Limits
linkTitle: Capabilities and Limits
description: Verified capabilities, explicit unfinished work, and the current release scope.
icon: fa-solid fa-list-check
weight: 20
---

## Implemented {#implemented}

- PL compilation, expressions, static cursors, exceptions, procedure/function/package bodies, and inter-routine calls.
- SQL rewrite rules are data in `config/rewrite-rules.toml`; `rules probe` anchors DuckDB 1.5.5.
- `EXECUTE IMMEDIATE` shares one pipeline for static text and runtime concatenation. `USING` binds are not implemented (`ENG-0058`).
- Materialization uses batched INSERT, and write-back uses `copy_in` (COPY FROM STDIN).
- `compile --dir` uses codeweb 0.9.7 to produce run plans and writes the snapshot with `--sync-manifest`.
- `call --trace` provides text/jsonl audit logs, and routine sources persist in `spinduck_routines`.
- The exam baseline records 136/136 files compiled (54 routines). The full `exam` tree is 182/187; the remainder fails explicitly.

## Unfinished {#unfinished}

- `RETURN NEXT`, `PIPE ROW`, collection-element assignment, and parameterized cursor calls are rejected at compile time. Collection-element reads still fail later at runtime (`KERNEL-0010`).
- SQL-context macro path ③ and UDF path ① remain deferred. Unregistered procedural calls produce an explicit catalog error.
- Published targets are Linux x86_64, Linux aarch64, and Windows x86_64 only (`v0.1.1`, `v0.1.2`). macOS universal builds and Windows 7 are in the platform matrix but have no release job.
- The Windows x86_64 artifact is not self-contained; the target needs the VC++ 2015–2022 x64 runtime.
- Current golden baselines come from openGauss 5.0.0. Differences when a GaussDB instance is unavailable are recorded in `docs/validation.md` V10.
