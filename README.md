# SpinDuck

把 **GaussDB / openGauss 存储过程**跑在 **DuckDB** 上的独立执行引擎。

- **不是** SQL 方言翻译器，而是完整的过程执行引擎：PL 语法解析（复用
  `lib/ogsql-parser`）→ 内部 IR → 树遍历解释器；控制流、变量、游标、异常、
  事务标记全部在 Rust 内实现，SQL 语句下发 DuckDB 执行。
- **内核锚定**：DuckDB **1.5.5**（`duckdb` crate `=1.10505.0`，bundled 静态链接）。
- **数据通路**：GaussDB 物化进 DuckDB（默认 `COPY STREAM` 快路径，入库前失败自动回落
  500 行 `INSERT`）→ 引擎处理 → 结果回写 GaussDB（`sync` 三模式 `append` / `slice` /
  `upsert`，PG 线协议 `gaussdb::sync`；当前 `NoTls` 明文，见「已知限制」）。
- **发版**：最新为 `v0.4.0`；预编译产物仅 Linux x86_64 / aarch64 与 Windows x86_64
  （平台矩阵 3/6），详见「发版产物」。

设计文档：[`docs/architecture.md`](docs/architecture.md)（机制）；
实证记录：[`docs/validation.md`](docs/validation.md)（V1–V61）；
工程规范：[`AGENTS.md`](AGENTS.md)。

## 快速开始

```bash
git submodule update --init lib/ogsql-parser   # path 依赖，编译必需（fastaas 为私有项目，不拉取）
cd spinduck

cargo build --features cli                  # 默认 native（DuckDB bundled）
cargo build --features cli,gauss            # 追加 GaussDB 连接器（发版产物同此组合）

./target/debug/spinduck version
./target/debug/spinduck help
```

`spinduck` 共 12 个子命令（以 `spinduck/src/cli/args/mod.rs` 为准）：`version`、`help`、
`compile`、`rules probe`、`explain`、`materialize`、`sync`、`deploy`、`query`、`compare`、
`batch`、`call`。预编译二进制见「发版产物」。

### 1. 语料编译体检

clone 后即可复现（语料在仓库内）：

```bash
./target/debug/spinduck compile ../golden/case_corpus_purchase/sql
# OK   …/PKG_SPLIT_TRADE_STEP3_SH.sql  routines=2
# summary: files=7 ok=7 failed=0 routines=6
```

全量基线体检跑的是考题语料，那棵树在 `lib/fastaas` 子模块里（私有仓库，需
`git submodule update --init lib/fastaas` 且有访问权限；不在本仓库的 clone 面内）：

```bash
./target/debug/spinduck compile ../lib/fastaas/exam/清算拆分优化考题/基线代码
# summary: files=136 ok=136 failed=0 routines=54
```

逐文件独立编译、输出 `OK/FAIL` 与失败原因直方图；`FAIL` 时退出码为 1。
非 UTF-8（GBK）源码按有损 UTF-8 解码并标注 `(non-utf8)`。

### 2. 注册并调用例程

```bash
./target/debug/spinduck call --db /tmp/w.duckdb \
  --file ../golden/case_split_agg/sql/routines/routine.sql \
  prc_agg_fund "'20240105'"
# OUT … / RETURN …
```

参数按字面量推断：`42`（整数）、`1.25`（小数）、`'abc'`（字符串）、`null`、`true`。

### 2.1 运行日志（`--trace`）

一条调用执行了哪些 SQL、绑定值是什么，用 `--trace` 落盘（stdout 契约不受影响；缺件即红时
不产出任何日志文件；**日志目标已存在即 `ENV-0016` 拒绝执行**——重跑等于清掉上一轮的审计证据，
所以宁可不动，请换新路径）：

```bash
LOG=/tmp/run-$(date +%Y%m%dT%H%M%S).log   # 一次调用一份新日志；旧的那份不会被碰
./target/debug/spinduck call --plan .spinduck/plan/<包>.<过程>.toml --db /tmp/w.duckdb \
  --trace "$LOG" '20260105' ''
tail -f "$LOG"                        # 默认 text：每行一个事件，SQL 只给 sqlid + 前 96 字符
grep '^sq-978f03531652' "$LOG.sql"    # sidecar：sqlid → SQL 全文（同前缀 + .sql）

# 日志 ↔ IR 对齐：这条静态 SQL 在这次运行里跑了几次、绑定怎么变的、哪条一次都没跑
./target/debug/spinduck explain --file sql/routines/PKG_X.sql --trace "$LOG" pkg_x.prc_y
```

`--trace-format jsonl` 切机器可读形态（§11.2 字段契约），`--trace-level stmt|sql|bind|all`
控制详细度（默认 `bind`：绑定值入行；`all` 才逐条记 IR 指令）。落地口径与已知缺口见
`docs/architecture.md` §11.2「落地口径」与 `docs/validation.md` V39 / V40。

### 3. GaussDB 物化 / 回写

连接信息走环境变量（口令不进命令行）：

```bash
# 先启动参照容器（复现包见 golden/README.md）
docker compose -f golden/gaussdb-docker/docker-compose.yml up -d
export SPINDUCK_OG_HOST=127.0.0.1 SPINDUCK_OG_PORT=5433 \
       SPINDUCK_OG_USER=gaussdb SPINDUCK_OG_PASSWORD="$GS_PASSWORD" SPINDUCK_OG_DB=postgres

./target/debug/spinduck materialize --db /tmp/w.duckdb --table mid_yjqs_detail
./target/debug/spinduck materialize --db /tmp/w.duckdb --table mid_yjqs_detail \
  --where "bcrq = '20240105'"                       # 按分区键增量
./target/debug/spinduck sync --db /tmp/w.duckdb --table dat_inst_fund_cjqs \
  --cols bcrq,fund_code,scdm,cjsl,cjje,fee           # 缺省 --mode append

# 三种回写模式（前置守卫 G1 schema / G2 slice 越界 / G3 upsert key / G4 目标唯一索引）
./target/debug/spinduck sync … --mode slice  --slice bcrq=20240105          # 同事务先删该切片再追加
./target/debug/spinduck sync … --mode upsert --key bcrq,fund_code           # 目标 key 须有唯一/PK 索引
```

物化默认走 `COPY STREAM` 快路径（多表 `--table a,b` 并行，`--jobs <n>`；CSV 行数与入库行数
交叉核对）；**入库前**失败自动回落 500 行/语句批量 `INSERT`，入库后的失败不回落。
对真实例的操作纪律与尚未落地的门禁见 `docs/runbook-real-gaussdb.md` 与「已知限制」。

### 4. 规则探针

```bash
./target/debug/spinduck rules probe ../config/rewrite-rules.toml
# rules: … target_duckdb=1.5.5 probe_duckdb=1.5.5 match=true
```

### 5. 项目态编译与运行计划（compile --dir）

在项目根（含 `spinduck.toml`）声明本项目对外可调用的存过全名，项目态 `compile`
从这些入口（或显式 `--entry`，独立例程可用裸名）出发，经进程内嵌入的 codeweb v0.9.11 图求闭包、
按入口落盘运行计划，并对入口链可达例程做 IR 体检——缺件即红，不留"生成了但跑不通"
的中间态（同文件不可达例程不进体检，口径见 `docs/design-compile.md`「体检范围」）：

```toml
# spinduck.toml —— 示意声明形状：[[entry]] 允许多条，全名必须是 package.procedure 形态
# （下面的例程名不属于在库用例项目，只为展示多入口与 kind 的写法）
[[entry]]
routine = "pkg_split_trade_step2.prc_pre_deal_shjycf"   # 缺省 kind = procedure

[[entry]]
routine = "pkg_qq_split.prc_general_deal_inst_sh_buy"
kind = "function"
```

下面是输出形态（契约示意，逐字口径见 `tests/cli/compile_entry.rs` 与
`compile_manifest.rs`；codeweb 已嵌入进程内，无需外部 CLI）：

```bash
./target/debug/spinduck compile --dir ../golden/case_corpus_purchase --sync-manifest
# manifest: ../golden/case_corpus_purchase/.spinduck/conf/spinduck.runtime.toml (updated|unchanged)
# plan: …/.spinduck/plan/pkg_split_trade_step3_sh.prc_trd_deal_purchase.toml (updated|unchanged)
# plan: target=pkg_split_trade_step3_sh.prc_trd_deal_purchase routines=3 tables=1 missing=0
# compile: entries=1 missing=0 failed=0 dynamic=0
```

缺件/体检失败时长这样（示意片段）：

```
# MISS relation:t_missing <- prc_x          # 缺件归属到引用它的例程，同时写进计划 [[missing]]
# FAIL sql/routines/bad.sql  [ENG-0022] …   # IR 体检失败，在 compile: 摘要之后逐条列出
# compile: entries=1 missing=1 failed=0 dynamic=0
```

出现 `MISS`/`FAIL` 退出码为 1。`--sync-manifest` 同时把可调用面与资产绝对路径写成
运行态快照 `<home>/conf/spinduck.runtime.toml`（唯一写入者 = `compile --sync-manifest`，
禁止手改；写入成功后删除旧名快照 `conf/spinduck.toml`）；把该目录单独交给运行侧
即可脱离研发态目录复现同一结论。旧 `plan`/`verify` 子命令已删除（issue #38）：
计划面收敛到 `compile --entry`，链路核验（`verify_project`）保留为库级守护测试
（`tests/verify_chain.rs`），不再是 CLI 契约。

## 能力矩阵

| 能力 | 状态 |
|---|---|
| PL 编译：赋值/IF/ELSIF/CASE/LOOP/WHILE/FOR(range)/GOTO/标签/嵌套块 | ✅ |
| PL 表达式：算术/比较/布尔三值/`BETWEEN`/`IN`/一元负/括号/函数调用 | ✅ |
| 声明段：变量（含初值）、静态游标、`%TYPE`/`%ROWTYPE` 类型名 | ✅（类型名仅解析，运行期按值） |
| 游标：`OPEN`/`FETCH INTO`/`%FOUND`/`%NOTFOUND`/`%ROWCOUNT`/`%ISOPEN`/`CLOSE` | ✅（带参游标 `CURSOR c(args)` 声明段编译期不报错，拒绝只发生在 `OPEN c(args)` 调用点，见下） |
| `FOR rec IN <query>` / `FOR rec IN <cursor>` | ✅（脱糖为隐式游标） |
| 异常：`EXCEPTION WHEN <cond>` 匹配、未捕获上抛、`SQLSTATE` 匹配 | ✅ |
| 例程：`CREATE PROCEDURE`/`FUNCTION`/`PACKAGE BODY`、IN/OUT/INOUT、过程间调用 | ✅ |
| SQL 上下文函数分派 | ✅ 表达式级→内核宏（路径③）；已注册例程调用→参数元组缓存化下沉（路径②，`sqlfn`）；路径① UDF 仍推迟（`architecture.md` §8.3） |
| `EXECUTE IMMEDIATE`（静态文本与运行期拼接同一管线） | ✅ 与 OPEN FOR 共用解析/改写管线；`USING` 绑定 ⛔ 待做（`ENG-0058`，变量须先拼进文本） |
| 事务标记 `COMMIT`/`ROLLBACK` | ✅ 统一事务边界：最外层调用包 `BEGIN…COMMIT`，过程内 `COMMIT`/`ROLLBACK` 即时生效并重开（`architecture.md` §3.5） |
| GaussDB 物化 | ✅ 默认 `COPY STREAM` 快路径 + 入库前失败自动回落 500 行/语句批量 `INSERT` + 多表并行 + CSV 行数交叉核对（V27；回落前的批量 INSERT 基线 100k 行 25.6s，见 V26.4） |
| GaussDB 回写 `sync` | ✅ `append` / `slice` / `upsert` 三模式 + G1–G4 前置守卫（V50）；append/slice 走驱动 `copy_in`（COPY FROM STDIN）。⚠️ 仅在 openGauss 5.0.0 容器上实测，真 GaussDB 实例端到端对账与千万级实证未闭环；`NoTls`；破坏性门禁未实现 |
| 编译期 SQL 门禁 | ✅ Gate 1A/1B（IR 与引用/列）、Gate 2A/2B（顶层 DDL 与 stub prepare）；1B/2B 只覆盖入口链可达例程（`docs/design-compile.md`） |
| `batch`（`.sdsh` 多指令同进程脚本） | ✅ 见 `docs/spinduck-batch-sdsh-design.md` |
| 集合化执行（V2/V3/V3.1）+ `call --loop-parallel` + 回退 lookup 缓存 | ✅ 已落地；⚠️ 外部通用语料覆盖仍窄：80 个探针里论文与基准案例 0/80 可转换（`docs/performance-optimization/docs/spinduck-set-oriented-gap-report.md`） |
| `rownum = 1` 首行谓词 | ✅ `[patterns] rownum_first_row`（AST 级，语料 42 处：顶层 SELECT 与 `INSERT … SELECT` 子查询；UPDATE/DELETE 无对应语法位，原样下发由内核报错） |
| 记录变量限定字段下发 SQL（`INSERT … VALUES (r.field)`） | ✅ `BindSrc::Field`（`$v_<rec>__<field>` 绑定） |
| `%ROWTYPE` 整行记录 + 显式 `FETCH c INTO rec` | ✅ |
| PL 上下文 `@` 标记函数（`TO_CHAR`/`TO_DATE`/`INTERVALTONUM`） | ✅ SQL-first 下沉（`SqlFn`，保留日期中间类型；`日期±n` 自动 `to_days`） |
| **SQL 上下文例程调用**（`UPDATE SET f(col)` / 游标 WHERE / INSERT VALUES 中的 PL 函数） | ✅ 参数元组缓存化下沉（`sqlfn`，确定性前提 + 10 万元组上界） |
| `%NOTFOUND` 空游标 / `SQLERRM` / `UPDATE` 去别名 / `SELECT INTO` 行数语义（0 行 `NO_DATA_FOUND`、>1 行 `TOO_MANY_ROWS`，静态与动态同口径） | ✅ |
| 黄金对比 | ✅ `golden/`：toy 用例 + 语料级逐字函数（stock_kind / min_tax）+ 核心过程（purchase） |
| 合并 COMMIT 开关（`Engine::batch_commit`） | ✅ 默认 OFF（§3.5 逐行即时提交不变）；ON 时过程内 INSERT 攒批合并 + COMMIT 吞并 + 出口统一提交（100k 稳态 938s→316s；CLI `call --batch-commit`，大业务配 `--step-budget` 放大预算；失败行数据级跳过的偏差点见 writebuf.rs，validation V26.3/V26.7） |
| 用例原生断言层（无容器） | ✅ `[[case.assert]]`（`rows`/`call`/`out`/`error` 四维，进程内内核逐值比对）+ 语料形态覆盖门禁 `config/corpus_forms.toml`（`architecture.md` §12.1、validation V21） |
| 审计日志 `call --trace`（text/jsonl、四级阶梯、sqlid + sidecar 全文反查）与 `explain --trace` 关联视图 | ✅ 逐条全量、逐行 flush、缺件即红不留文件（validation V39；§11.2「落地口径」列明 `elapsed_us`/`step`/轮转未落地） |
| 项目态编译 `spinduck compile --dir` | ✅ 进程内嵌入 codeweb v0.9.11 图闭包 → 按入口落盘运行计划 + IR 体检 + 缺件即红；`--sync-manifest` 写运行态 `conf/spinduck.runtime.toml` 快照（`architecture.md` §11.1、§12.1；旧 `plan`/`verify` 子命令已删除，issue #38） |
| `RETURN NEXT` / `PIPE ROW` / 集合类型（嵌套表/数组）/ 带参游标 | ⛔ 待做（语料仅 3+1 例；`RETURN NEXT`/`PIPE ROW`/集合元素**赋值**/`OPEN c(args)` 编译期显式拒绝，集合元素**读取**不属拒绝面，见「已知限制」） |
| 例程目录持久化 | ✅ 内核内 `spinduck_routines` 表存源 DDL 文本，`reload_catalog` 按当前规则重放编译（`--db` 落盘后跨进程恢复） |

语料实证：考题基线 **136/136 文件编译通过（54 例程）**；`exam` 全树 182/187
（余 5 例：3 集合赋值 `v_info_tab := …`（同一形态在三份收集件里各计一次）+ 1 带参游标
`OPEN` + 1 声明了例程却未登记任何例程，均为显式拒绝）。详见 `docs/validation.md` V9、V23。

## 测试与门禁

```bash
cd spinduck
cargo fmt --all
cargo clippy --all-features -- -D warnings
cargo test --all-features                     # 单元 + 集成 + 内核探针 + CLI 契约

# GaussDB 相关（openGauss 容器）
SPINDUCK_OG_HOST=127.0.0.1 SPINDUCK_OG_PORT=5433 SPINDUCK_OG_PASSWORD="$GS_PASSWORD" \
  cargo test --features gauss --test gauss_e2e --test golden_gauss --test golden_corpus_gauss
```

测试分层（`AGENTS.md` §4）：单元（`src/**`）、集成（`tests/`，假执行器）、
内核探针（真实 DuckDB）、CLI 契约、黄金对比（openGauss 基线）。

## 发版产物

`.github/workflows/release.yml` 在 push `vX.Y.Z` tag 时构建并发布 GitHub Release：

| 资产 | 目标 | 说明 |
|---|---|---|
| `spinduck-<ver>-linux-x86_64.tar.gz` | `x86_64-unknown-linux-gnu` | cargo-zigbuild 锚定 glibc 2.28 符号 |
| `spinduck-<ver>-linux-aarch64.tar.gz` | `aarch64-unknown-linux-gnu` | 同上（国产化环境按此交付） |
| `spinduck-<ver>-windows-x86_64.zip` | `x86_64-pc-windows-msvc` | 需目标机装 VC++ 2015-2022 x64 运行库 |
| `SHA256SUMS.txt` | — | 覆盖上述全部资产 |

发布前三道断言，任一不过即不发：tag 版本 == `spinduck/Cargo.toml` 的 `version`；
产物实际要求的 `GLIBC_*` 符号最大值 ≤ 2.28（`scripts/ci/check_max_glibc.py` 反查
ELF 版本化符号，不采信构建参数写了什么）；每个目标从**打包后的压缩包**里解出来跑
`call prc_smoke 14 null` 并断言 `OUT p_o = 42`。`workflow_dispatch` 入口只构建上传
artifact、不发布（实测与踩坑记录见 `docs/validation.md` V25）。

构建参数：自 `v0.1.5` 起 `release.yml` 以 `--features cli,gauss` 构建（此前产物不含
GaussDB 连接器）。

已发布版本：最新 `v0.4.0`（`v0.1.1` 首跑、`v0.1.2` 复跑，含发版矩阵与缓存缺陷修复的
证据，见 V25）——每版为三个目标的压缩包 + `SHA256SUMS.txt` 四个资产，断言原文（含
Windows 侧 `dumpbin /dependents` 的静态导入清单）与差异登记在 V25。发版按
"bump 随 PR 落地 → 常驻五门禁绿 → 合并 → tag 打在 CI 已验证的 main head"顺序进行。

当前落地 3/6 个目标；macOS 双架构与 Windows 7 在 `AGENTS.md` §10 矩阵内，但**当前没有发版 job**。

## 关键约束

1. **接缝纪律**：DuckDB API 只出现在 `sql/exec_native.rs`；编译器/解释器只依赖
   `SqlExecutor`/`TraceSink` 两个 trait。
2. **变量替换**：PL 变量在 SQL 文本内改写为命名占位符 `$v_<name>`（字符串字面量
   与引号标识符不替换），按名绑定，避免 `?` 位置错配。
3. **错误域**：`ENG-####`（引擎缺陷）/`KERNEL-####`（内核）/`BIZ-####`（业务，
   含 `NO_DATA_FOUND`/`TOO_MANY_ROWS`）/`ENV-####`（环境），在产生点标注。
4. **规则数据化**：方言差异（函数映射、类型映射、格式串、拒绝清单）在
   `config/rewrite-rules.toml`，引擎只实现规则应用；规则变更随探针测试同 PR。
5. **平台**：Linux glibc ≥ 2.28 / macOS 12+ / Windows 10+；Win7 仅发版交叉编译
   （见 `AGENTS.md` §10）。

## 已知限制

- `RETURN NEXT`/`PIPE ROW`（编译器兜底支 `ENG-0022`）、集合元素赋值 `t(i) := v`
  （`ENG-0022`）、带参游标 `OPEN c(args)`（`ENG-0048`）与 `FOR r IN c(args)`
  （`ENG-0059`）编译期显式拒绝，不静默错译；但**集合元素读取** `v := t(i)` 会编成
  标量函数调用，到运行期才报 `KERNEL-0010`——该形态语料真实存在（`PKG_IMPORT_EXCEL`
  的 `v_info_tab(1)`），拒绝面尚未覆盖，登记为待补（V23）。
- SQL 上下文的**过程级**函数（含控制流）调用：已在例程目录登记的走参数元组缓存化
  下沉（`sqlfn`，路径②；确定性前提 + 10 万元组上界；上下文互引显式拒绝 `BIZ-0160`），
  其余名字（宏路径③只覆盖纯表达式函数、UDF 路径①仍推迟）会得到 `KERNEL-0010`
  Catalog Error，属明确失败、不静默降级。
- 物化与回写已不是逐行往返：V26 先落地批量通道（物化 500 行/语句多值 INSERT、回写
  `copy_in`），V27 起物化默认 `COPY STREAM`，入库前失败回落到上述 INSERT。open issue
  `#20`（PR #14 评审的文档纠偏）、`#21`（COPY STREAM 边界项）待处理。
- **`NoTls` 硬编码**：连接器不支持 TLS，`sslmode=require` 的实例连不上
  （`docs/design-production-gaussdb.md`）。**破坏性门禁**（`ALLOW_SCHEMA_DROP` /
  `ALLOW_SHADOW_CREATE`）**未实现**，对真实例只读靠操作者纪律
  （`docs/runbook-real-gaussdb.md`）。
- 真 GaussDB 实例上的端到端对账、千万行量级实证**未闭环**；现有实证来自 openGauss
  5.0.0 容器与回环夹具。
- open issue `#40`：相对 `--dir` 下运行态快照写入相对路径，"运行态目录自足"尚不成立。
- GaussDB/openGauss 的 **sha256 口令认证已可用**（2026-11-07 换驱动）：数据通道由纯 Rust
  `postgres` 改为 `rust-opengauss` 的同步门面 `gaussdb::sync::*`（实现 sha256 /
  md5-sha256 / SM3），默认口令形态实例直连由 `tests/gauss_sha256.rs` 三条断言锁定
  （`cargo test --features gauss-sha256`，compose 内新增 `gaussdb-sha256` 服务，见 V24）。
  golden 参照实例**仍保持 md5 口径**不变——撤掉这个后门等于同时改参照实例与认证面，
  拆成独立决策（V24「未做的事」）。代价：`gauss` feature 变为 git 依赖（`rev` 钉住），
  `cargo audit` 对它没有公告面，见 `architecture.md` 决策记录 ⑫。
- Windows x86_64 产物**不是自包含**：`x86_64-pc-windows-msvc` 走默认动态 CRT（静态
  `+crt-static` 只属 `AGENTS.md` §10 的 Win7 行），目标机通常需要 VC++ 2015-2022 x64
  运行库。每次发版由 release job 的 `dumpbin /dependents` 打印该 exe 的静态导入 DLL
  清单作为产物侧证据（delay-load / 运行时 `LoadLibrary` 的依赖不在这张面上）；
  在装了 Visual Studio 的 CI runner 上冒烟通过**不等于**裸机可直接跑（V25）。
- macOS 与 Windows 7 尚无发版入口：§10 矩阵的这两类目标既无 job 也无构建证据。
- 黄金基线当前由 openGauss 5.0.0 产出（GaussDB 实例不可达），差异见 V10。
