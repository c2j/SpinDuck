//! 物化通道（§13.1，V27 COPY STREAM 快路径 + V26 INSERT 回落 + 多表并行）。

use super::{db_err, GaussConn};
use crate::error::EngineError;
use crate::exec::BindMap;
pub use crate::io::MaterializeMode;
use crate::value::SpinValue;
use std::io::Read;
use std::io::Write;
use std::path::Path;

/// 一次物化的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializeOutcome {
    /// 物化行数：快路径为本地表行数差值（且与 CSV 数据行数核对一致）；
    /// 回落路径为 INSERT 推送的行数（chunk 计数）。
    pub rows: usize,
    /// 实际生效的通道。
    pub mode: MaterializeMode,
    /// 快路径失败回落 INSERT 时的降级原因（快路径成功为 `None`；#17 降级可观测：
    /// CLI 据此写 stderr WARN，stdout 契约不变）。
    pub degraded: Option<String>,
}

/// 本地行数查询的时点。
///
/// DuckDB 1.5.5 对已 checkpoint 的非空表把 `count(*)` 规划成
/// `COLUMN_DATA_SCAN`（读落盘行组基数）。prepared 计划只在 catalog 身份变化时
/// 重绑，追加行不会作废它。`SqlExecutor::query` 走 `prepare_cached`，物化后的
/// 计数若与物化前同文，会复用旧计划，差值恒为 0，交叉核对误报 `ENV-0020`
/// （数据已入库）。两代 SQL 文本不同，迫使追加之后重新 prepare。
#[derive(Clone, Copy)]
enum CountAt {
    BeforeLoad,
    AfterLoad,
}

/// 快路径失败分类（#16）：`loaded = true` 表示 `COPY FROM` **已成功入库**——
/// 此时自动回落 INSERT 会把本地表灌成两倍行数，必须直接上抛，绝不回落。
#[derive(Debug)]
struct FastPathFailure {
    err: EngineError,
    loaded: bool,
}

/// 单表物化参数（可选 WHERE、临时 CSV 目录与显式通道模式）。
#[derive(Debug, Clone, Copy)]
pub struct MaterializeOptions<'a> {
    /// 可选 WHERE 过滤条件。
    pub where_clause: Option<&'a str>,
    /// 临时 CSV 落盘目录（仅快路径使用）。
    pub workdir: &'a Path,
    /// 物化通道（默认 `CopyStream`；显式 `InsertBatch` 跳过快路径）。
    pub mode: MaterializeMode,
}

impl GaussConn {
    /// 物化（§13.1）：GaussDB 表（可带 WHERE）→ 本地 DuckDB 表（默认 COPY STREAM）。
    pub fn materialize(
        &mut self,
        duck: &dyn crate::exec::SqlExecutor,
        table: &str,
        where_clause: Option<&str>,
        workdir: &Path,
    ) -> Result<MaterializeOutcome, EngineError> {
        self.materialize_with_options(
            duck,
            table,
            MaterializeOptions {
                where_clause,
                workdir,
                mode: MaterializeMode::CopyStream,
            },
        )
    }

    /// 物化（§13.1 / design §3.3）：支持每表显式指定 [`MaterializeMode`]。
    /// 要求 DuckDB 侧表已由 deploy 通道建好（类型一致，§13.1 类型保真）；
    /// 缺表在拉取前由 [`Self::ensure_local_table`] 显式红（V26.11，消灭零行假绿）。
    ///
    /// - `CopyStream`（默认）：走 COPY STREAM 快路径（D14：两侧显式 `NULL '\N'`，
    ///   DuckDB 侧 `ALLOW_QUOTED_NULLS false`）；入库前失败自动回落 500 行批量
    ///   INSERT 并通过 `degraded` 报告原因，入库后失败绝不回落（#16）。
    /// - `InsertBatch`（显式逃生门）：跳过 COPY STREAM，直走批量 INSERT，且
    ///   `degraded = None`（不计为降级）。
    pub fn materialize_with_options(
        &mut self,
        duck: &dyn crate::exec::SqlExecutor,
        table: &str,
        opts: MaterializeOptions<'_>,
    ) -> Result<MaterializeOutcome, EngineError> {
        Self::ensure_local_table(duck, table)?;
        let select_sql = match opts.where_clause {
            Some(w) => format!("SELECT * FROM {table} WHERE {w}"),
            None => format!("SELECT * FROM {table}"),
        };
        Self::dispatch_materialize(
            self,
            opts.mode,
            |conn| conn.materialize_copystream(duck, table, &select_sql, opts.workdir),
            |conn| conn.materialize_insert_batch(duck, table, &select_sql),
        )
    }

    /// 按配置通道分发（#20 显式逃生门接缝，单测无需真连接即可锁定分支行为）：
    /// - `InsertBatch`：跳过 COPY STREAM，直走批量 INSERT，且 `degraded = None`；
    /// - `CopyStream`：先走快路径，入库前失败经 [`Self::apply_fast_failure`] 自动回落。
    fn dispatch_materialize<S, C, I>(
        state: &mut S,
        mode: MaterializeMode,
        copy_stream: C,
        insert_batch: I,
    ) -> Result<MaterializeOutcome, EngineError>
    where
        C: FnOnce(&mut S) -> Result<MaterializeOutcome, FastPathFailure>,
        I: FnOnce(&mut S) -> Result<usize, EngineError>,
    {
        match mode {
            MaterializeMode::InsertBatch => insert_batch(state).map(|rows| MaterializeOutcome {
                rows,
                mode: MaterializeMode::InsertBatch,
                degraded: None,
            }),
            MaterializeMode::CopyStream => match copy_stream(state) {
                Ok(out) => Ok(out),
                Err(fast) => Self::apply_fast_failure(fast, || insert_batch(state)),
            },
        }
    }

    /// 快路径失败的处理分岔（#16 守护接缝，`insert_batch` 闭包注入使单测无需
    /// 真连接）：`loaded = true`（COPY 已入库）时直接上抛、**绝不回落 INSERT**——
    /// 否则本地表行数翻倍且 `rows` 报单份数量，错误数据 + 错误计数双重伪装；
    /// `loaded = false`（入库前失败）回落 500 行批量 INSERT，降级原因随
    /// [`MaterializeOutcome::degraded`] 带出（#17 可观测），双失败才拼进消息。
    fn apply_fast_failure<F>(
        fast: FastPathFailure,
        insert_batch: F,
    ) -> Result<MaterializeOutcome, EngineError>
    where
        F: FnOnce() -> Result<usize, EngineError>,
    {
        if fast.loaded {
            return Err(fast.err);
        }
        insert_batch()
            .map_err(|insert_err| {
                EngineError::env(
                    20,
                    format!(
                        "快路径失败（{}），INSERT 回落亦失败：{insert_err}",
                        fast.err
                    ),
                )
            })
            .map(|rows| MaterializeOutcome {
                rows,
                mode: MaterializeMode::InsertBatch,
                degraded: Some(fast.err.to_string()),
            })
    }

    /// V27 快路径：COPY TO STDOUT CSV（流式落盘，不整表驻留内存）→
    /// DuckDB `COPY ... FROM`。入库前的失败交由调用方回落（`loaded = false`），
    /// 入库后的失败带 `loaded = true` 上抛（#16）；本方法不吞错。
    fn materialize_copystream(
        &mut self,
        duck: &dyn crate::exec::SqlExecutor,
        table: &str,
        select_sql: &str,
        workdir: &Path,
    ) -> Result<MaterializeOutcome, FastPathFailure> {
        let before = Self::local_count(duck, table, CountAt::BeforeLoad)
            .map_err(|err| FastPathFailure { err, loaded: false })?;
        // 列名经 prepare 取语句元数据（0 行查询在简单协议下无 Row 消息、
        // fetch_rows 的 schema 会是空的），COPY 的列清单按名对齐，
        // 与 INSERT 路径同一口径
        let cols = match self.source_columns(select_sql) {
            Ok(c) => c.join(", "),
            Err(err) => return Err(FastPathFailure { err, loaded: false }),
        };
        std::fs::create_dir_all(workdir).map_err(|e| FastPathFailure {
            err: EngineError::env(20, format!("物化临时目录 {}: {e}", workdir.display())),
            loaded: false,
        })?;
        let csv = workdir.join(format!(".spinduck-mat-{table}-{}.csv", std::process::id()));
        // 卸载期失败发生在入库前（loaded = false），回落 INSERT 安全
        let csv_rows = match self.copy_to_csv(select_sql, &csv) {
            Ok(n) => n,
            Err(err) => return Err(FastPathFailure { err, loaded: false }),
        };
        let load = crate::io::copystream_load_sql(table, &cols, &csv);
        if let Err(e) = duck.execute(&load, &BindMap::new()) {
            // 失败保留 CSV 供诊断（设计文档 §3.1），错误带路径；autocommit 下
            // 失败的 COPY 整条回滚、0 行入库，此形态回落 INSERT 安全
            return Err(FastPathFailure {
                err: EngineError::env(
                    20,
                    format!("DuckDB COPY FROM {} 失败（CSV 已保留）：{e}", csv.display()),
                ),
                loaded: false,
            });
        }
        Self::finalize_copystream(duck, table, before, &csv, csv_rows)
    }

    /// 快路径入库后的收尾（#16 接缝，单测可直测）：行数差值、CSV 行数交叉
    /// 核对（设计 §4 第 4 项——部分加载/重复加载的唯一独立哨兵）、清理临时 CSV。
    /// 此阶段数据已在本地表中，任何失败一律 `loaded = true` 上抛，绝不回落；
    /// 唯一例外是 CSV 清理失败——设计 §3.1 本就是「失败保留供诊断」，降级为
    /// 保留文件继续成功，不作为致命错误。
    fn finalize_copystream(
        duck: &dyn crate::exec::SqlExecutor,
        table: &str,
        before: i64,
        csv: &Path,
        csv_rows: usize,
    ) -> Result<MaterializeOutcome, FastPathFailure> {
        let loaded = |err: EngineError| FastPathFailure { err, loaded: true };
        let after = Self::local_count(duck, table, CountAt::AfterLoad).map_err(loaded)?;
        // 差值保持 i64 直呈（评审 nit）：after < before 时负数如实进错误消息，
        // 不做 usize 环绕伪装；核对通过后差值必然非负，再收敛成 usize
        let rows = after - before;
        if rows != csv_rows as i64 {
            return Err(loaded(EngineError::env(
                20,
                format!(
                    "行数交叉核对失败（表 {table}）：CSV 数据行数 {csv_rows}，\
                     本地行数差值 {rows}——部分加载/重复加载嫌疑，CSV 已保留供诊断"
                ),
            )));
        }
        // 清理失败非致命（§3.1 失败诊断现场自包含）：保留文件，不回落不报错
        let _ = std::fs::remove_file(csv);
        Ok(MaterializeOutcome {
            rows: rows as usize,
            mode: MaterializeMode::CopyStream,
            degraded: None,
        })
    }

    /// V26 批量 INSERT 路径（快路径回落；500 行/语句批量多值 INSERT，
    /// 字面量形态与逐行逐字一致，类型转换仍由 DuckDB 列类型完成）。
    fn materialize_insert_batch(
        &mut self,
        duck: &dyn crate::exec::SqlExecutor,
        table: &str,
        select_sql: &str,
    ) -> Result<usize, EngineError> {
        let (schema, rows) = self.fetch_rows(select_sql)?;
        let cols = schema.join(", ");
        let mut n = 0;
        const MAT_BATCH: usize = 500;
        for chunk in rows.chunks(MAT_BATCH) {
            let mut stmt = format!("INSERT INTO {table} ({cols}) VALUES ");
            for (i, r) in chunk.iter().enumerate() {
                if i > 0 {
                    stmt.push(',');
                }
                stmt.push('(');
                let vals: Vec<String> = r
                    .iter()
                    .map(|c| match c {
                        Some(s) => format!("'{}'", s.replace('\'', "''")),
                        None => "NULL".into(),
                    })
                    .collect();
                stmt.push_str(&vals.join(", "));
                stmt.push(')');
            }
            duck.execute(&stmt, &BindMap::new())?;
            n += chunk.len();
        }
        Ok(n)
    }

    /// 本地表当前行数（物化行数差值统计的基准）。
    fn local_count(
        duck: &dyn crate::exec::SqlExecutor,
        table: &str,
        at: CountAt,
    ) -> Result<i64, EngineError> {
        let sql = match at {
            CountAt::BeforeLoad => format!("SELECT count(*) FROM {table}"),
            CountAt::AfterLoad => format!("SELECT count(*) AS spinduck_n FROM {table}"),
        };
        let mut s = duck.query(&sql, &BindMap::new())?;
        match s.fetch_many(1).first().and_then(|r| r.first()) {
            Some(SpinValue::Int(c)) => Ok(*c),
            other => Err(EngineError::env(
                15,
                format!("本地行数检查返回异常值 {other:?}（表 {table}）"),
            )),
        }
    }

    /// COPY TO STDOUT（D14：显式 `NULL '\N'`——空串保持 `""`，NULL 保持 `\N`，
    /// 两侧同一标记，空串不得塌缩成 NULL）流式写入 `csv_path`。
    /// 返回 CSV 数据行数（表头除外）：落盘与计数同一次流式循环完成（评审 P1
    /// 修正——不事后读文件，编码无关、零额外 I/O、零内存驻留）。
    fn copy_to_csv(&mut self, select_sql: &str, csv_path: &Path) -> Result<usize, EngineError> {
        let copy_sql =
            format!("COPY ({select_sql}) TO STDOUT WITH CSV HEADER DELIMITER ',' NULL '\\N'");
        let mut reader = self.client.copy_out(&copy_sql).map_err(db_err)?;
        let file = std::fs::File::create(csv_path)
            .map_err(|e| EngineError::env(20, format!("创建 {}: {e}", csv_path.display())))?;
        let mut writer = std::io::BufWriter::new(file);
        let mut counter = CsvRecordCounter::default();
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| EngineError::env(20, format!("gaussdb copy_out: {e}")))?;
            if n == 0 {
                break;
            }
            counter.feed(&buf[..n]);
            writer
                .write_all(&buf[..n])
                .map_err(|e| EngineError::env(20, format!("gaussdb copy_out: {e}")))?;
        }
        writer
            .flush()
            .map_err(|e| EngineError::env(20, format!("gaussdb copy_out flush: {e}")))?;
        counter.finish()
    }

    /// 源端列名（按 SELECT 输出序）：prepare 的语句元数据在零行时同样完整。
    fn source_columns(&mut self, select_sql: &str) -> Result<Vec<String>, EngineError> {
        let stmt = self.client.prepare(select_sql).map_err(db_err)?;
        Ok(stmt
            .columns()
            .iter()
            .map(|c| c.name().to_string())
            .collect())
    }
}

/// `open_source` 取**独立** GaussDB 连接（`copy_out` 需 `&mut client`），
/// 并持有传入的第 i 个本地执行器（同库多连接，MVCC 处理并发写不同表）。
///
/// 单表失败不中断其余表（快照批次语义）；结果按输入表序返回，失败以
/// `Err` 体现，由调用方决定呈现与退出码。表数少于 `jobs` 时按表数收敛。
mod parallel;
pub use parallel::{materialize_parallel, materialize_parallel_with_progress, MaterializeBatch};

/// CSV 记录计数状态机（评审 P1 修正）：字节级、编码无关——`"` `,` `\n` `\r`
/// 均为 ASCII 定界符，不可能是 UTF-8 尾字节（≥0x80）或 GBK/Big5 尾字节
/// （≥0x40）的组成部分，故 SQL_ASCII/GBK 等非 UTF-8 源端下扫描同样安全；
/// 随卸载流式喂入，不读文件、不整文件驻内存。
#[derive(Default)]
struct CsvRecordCounter {
    records: usize,
    in_quotes: bool,
    in_record: bool,
    saw_any: bool,
}

impl CsvRecordCounter {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.saw_any = true;
            match b {
                b'"' => {
                    self.in_quotes = !self.in_quotes;
                    self.in_record = true;
                }
                b'\n' if !self.in_quotes => {
                    if self.in_record {
                        self.records += 1;
                    }
                    self.in_record = false;
                }
                b'\r' if !self.in_quotes => {}
                _ => self.in_record = true,
            }
        }
    }

    /// 数据行数（记录数 − 表头；空输入报错，调用方归域 ENV）。
    /// `COPY ... HEADER` 至少产出一行表头，空流属异常（连接被断/服务端未返回），
    /// 报错而非放行 0 行。
    fn finish(self) -> Result<usize, EngineError> {
        let mut records = self.records;
        if self.in_record {
            records += 1;
        }
        if !self.saw_any {
            return Err(EngineError::env(20, "CSV 为空，无法核对行数".to_string()));
        }
        Ok(records.saturating_sub(1))
    }
}

#[cfg(test)]
mod tests;
