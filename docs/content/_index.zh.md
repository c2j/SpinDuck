---
title: SpinDuck
description: 把 GaussDB / openGauss 存储过程跑在 DuckDB 上的独立执行引擎。
---

SpinDuck 是存储过程执行引擎，不是 SQL 方言翻译器：用 `ogsql-parser` 解析过程体，编译为内部 IR，由 Rust 解释器执行控制流、变量、游标与异常，SQL 语句下发 DuckDB 内核（锚定 DuckDB 1.5.5）。

当前最新发版为 `v0.4.0`。预编译 CLI 仅覆盖 Linux x86_64、Linux aarch64（glibc ≥ 2.28，产物符号上限 2.28）与 Windows x86_64（平台矩阵 3/6）；macOS 与 Windows 7 尚无发版 job。

机制、实证与工程规范分别以仓库中的 `docs/architecture.md`、`docs/validation.md` 和 `AGENTS.md` 为准。本站只汇总其中已核实的事实，并如实列出已知限制。

从[快速上手]({{< relref "docs/getting-started" >}})开始，再阅读[能力与限制]({{< relref "docs/capabilities" >}})。
