---
title: 能力与限制
linkTitle: 能力与限制
description: 已验证能力、明确未完成项和当前发版范围。
icon: fa-solid fa-list-check
weight: 20
---

口径：发版 `v0.4.0`（及其后的 `main`）。详细实证见 `docs/validation.md`（V1–V61）。

## 已实现 {#implemented}

- **过程语言核心**：PL 编译、表达式、静态游标、异常、过程/函数/包体、过程间调用。SQL 改写规则数据化于 `config/rewrite-rules.toml`；`rules probe` 锚定 DuckDB 1.5.5。
- **动态 SQL**：`EXECUTE IMMEDIATE` 的静态文本与运行期拼接共用同一条解析/改写管线（早先的整体拒绝 `ENG-0062` 已于 2025-11-05 撤销）；`USING` 绑定尚未实现（`ENG-0058`）。
- **SQL 上下文调用**：表达式级函数下沉为内核宏（路径③，M6.5）；已登记例程经参数元组缓存化下沉（路径②，`sqlfn`，V15/V21.3）。推迟的只有路径①（Rust 标量 UDF）。
- **编译期 SQL 门禁**：Gate 1A/1B、Gate 2A/2B 分别检查例程 IR、引用与列、顶层 DDL 和 stub prepare；1B、2B 只覆盖入口链可达例程。
- **项目态编译**：`compile --dir` 进程内嵌入 `codeweb v0.9.11` 求闭包，生成运行计划，并通过 `--sync-manifest` 写快照。
- **执行与优化**：`batch` 在同一进程内运行 `.sdsh` 多指令脚本；集合化改写（V2/V3/V3.1）、`--loop-parallel`、回退 lookup 缓存已落地。外部通用语料的集合化覆盖仍然很窄：80 个探针的差距报告里，论文与基准案例 0/80 可转换（6 个 `Converted` 均为定标探针与仓库自有夹具）。
- **物化（GaussDB → DuckDB）**：默认走 `COPY STREAM` 快路径；入库前失败自动回落 500 行批量 `INSERT`；多表并行；快路径对 CSV 行数做交叉核对。
- **回写（DuckDB → GaussDB）**：`sync` 三模式（`append` / `slice` / `upsert`）及前置守卫 G1（schema 漂移）、G2（slice 越界）、G3（upsert key）、G4（目标 key 唯一索引）；append / slice 走驱动 `copy_in`（COPY FROM STDIN）。
- **可观测与持久化**：`call --trace` 提供 text/jsonl 审计日志；例程源经 `spinduck_routines` 持久化。
- **语料实证**：考题基线记录为 136/136 文件编译通过（54 个例程）；完整 `exam` 树为 182/187，其余为显式拒绝。
- **CLI**：12 个子命令（`version`、`help`、`compile`、`rules probe`、`explain`、`materialize`、`sync`、`deploy`、`query`、`compare`、`batch`、`call`）。
- **依赖**：SpinDuck 依赖 `ogsql-parser`、`gaussdb`（`rust-opengauss`）与 `codeweb`，不依赖 `CodeRoughcollie`。

## 未完成与已知限制 {#unfinished}

- `RETURN NEXT`、`PIPE ROW`、集合元素赋值和带参游标调用在编译期显式拒绝；集合元素读取仍会推迟到运行期失败（`KERNEL-0010`）。
- SQL 上下文里未登记的过程级调用，以及推迟的 UDF 路径①，得到明确的 catalog 错误，不静默降级。
- **GaussDB 连接**：不支持 TLS。连接器硬编码 `NoTls`，要求 `sslmode=require` 的实例连不上。
- **破坏性操作门禁未实现**（`ALLOW_SCHEMA_DROP` / `ALLOW_SHADOW_CREATE`，见 `docs/runbook-real-gaussdb.md`）。对真实例“只读”目前靠操作者自觉。
- 物化与回写已在 openGauss 5.0.0 容器与回环夹具上验证；**真实 GaussDB 实例上的端到端对账**与千万行量级实证尚未闭环。
- 未关闭的 issue：`#20`（PR #14 评审的文档纠偏项）、`#21`（COPY STREAM 边界项）、`#40`（相对 `--dir` 下运行态快照写入相对路径）。
- **发版范围**：`v0.4.0` 仅发布 Linux x86_64、Linux aarch64（glibc ≥ 2.28，产物符号上限 2.28）与 Windows x86_64（平台矩阵 3/6）；macOS 双架构与 Windows 7 没有发版 job。发版以 `--features cli,gauss` 构建（自 `v0.1.5` 起）。
- Windows x86_64 产物不是自包含，目标机需要 VC++ 2015–2022 x64 运行库。
- 当前黄金基线由 openGauss 5.0.0 产出；GaussDB 实例不可达时的差异记录见 `docs/validation.md` V10。
