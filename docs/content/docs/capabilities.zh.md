---
title: 能力与限制
linkTitle: 能力与限制
description: 已验证能力、明确未完成项和当前发版范围。
icon: fa-solid fa-list-check
weight: 20
---

## 已实现 {#implemented}

- PL 编译、表达式、静态游标、异常、过程/函数/包体、过程间调用。
- SQL 改写规则数据化于 `config/rewrite-rules.toml`；`rules probe` 锚定 DuckDB 1.5.5。
- `EXECUTE IMMEDIATE` 支持静态文本与运行期拼接共用管线；`USING` 绑定尚未实现（`ENG-0058`）。
- 物化使用批量 INSERT，回写使用 `copy_in`（COPY FROM STDIN）。
- `compile --dir` 基于 codeweb 0.9.7 生成运行计划，并通过 `--sync-manifest` 写快照。
- `call --trace` 提供 text/jsonl 审计日志；例程目录可经 `spinduck_routines` 持久化。
- 考题基线记录为 136/136 文件编译通过（54 个例程）。完整 `exam` 树为 182/187，其余为显式拒绝。

## 未完成 {#unfinished}

- `RETURN NEXT`、`PIPE ROW`、集合元素赋值和带参游标调用在编译期显式拒绝。集合元素读取仍会推迟到运行期失败（`KERNEL-0010`）。
- SQL 上下文的路径③宏与路径① UDF 仍推迟；未登记的过程级函数调用得到明确的 catalog 错误。
- 已发布目标仅有 Linux x86_64、Linux aarch64 和 Windows x86_64（`v0.1.1`、`v0.1.2`）。macOS 双架构与 Windows 7 在平台矩阵中，但没有发版 job。
- Windows x86_64 产物不是自包含，目标机需要 VC++ 2015–2022 x64 运行库。
- 当前黄金基线由 openGauss 5.0.0 产出；GaussDB 实例不可达时的差异记录见 `docs/validation.md` V10。
