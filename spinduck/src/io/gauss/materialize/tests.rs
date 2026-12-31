//! `io::gauss::materialize` 单测（自 `materialize.rs` 拆分，AGENTS §3；既有断言零改动）。

use super::parallel::run_parallel_tasks;
use super::*;
use crate::exec::{ExecOutcome, RowStream, SqlExecutor};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// 快路径收尾用假执行器：`query` 对含 `count(*)` 的语句回放 `count`；
/// `execute` 记录 SQL 且默认成功。`fail_query` 打开后 count 查询返回
/// 注入错误（#16：入库后 local_count 失败的形态）。
struct FakeCopyDuck {
    count: i64,
    fail_query: bool,
    seen_sql: RefCell<Vec<String>>,
}

impl FakeCopyDuck {
    fn loaded(count: i64) -> Self {
        Self {
            count,
            fail_query: false,
            seen_sql: RefCell::new(Vec::new()),
        }
    }

    fn broken(count: i64) -> Self {
        Self {
            count,
            fail_query: true,
            seen_sql: RefCell::new(Vec::new()),
        }
    }
}

impl SqlExecutor for FakeCopyDuck {
    fn query(&self, sql: &str, _binds: &BindMap) -> Result<RowStream, EngineError> {
        if sql.contains("count(*)") && self.fail_query {
            return Err(EngineError::env(20, "注入：入库后行数查询失败".to_string()));
        }
        Ok(RowStream::new(
            vec!["count_star()".into()],
            vec![vec![SpinValue::Int(self.count)]],
        ))
    }

    fn execute(&self, sql: &str, _binds: &BindMap) -> Result<ExecOutcome, EngineError> {
        self.seen_sql.borrow_mut().push(sql.into());
        Ok(ExecOutcome { rows_affected: 0 })
    }
}

// ---- #16：入库后失败绝不回落 INSERT（快路径收尾接缝） ----

/// 临时 CSV 夹具：`rows` 条数据行（自动加表头），落 `env::temp_dir()` 下
/// 的独立子目录，测试结束自行清理。
fn csv_fixture(name: &str, data_rows: &[&str]) -> (PathBuf, Vec<PathBuf>) {
    let dir = std::env::temp_dir().join(format!("spinduck-guard-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时夹具目录");
    let csv = dir.join("mat.csv");
    let mut body = String::from("c1,c2\n");
    for r in data_rows {
        body.push_str(r);
        body.push('\n');
    }
    std::fs::write(&csv, body).expect("写 CSV 夹具");
    (csv, vec![dir])
}

#[test]
fn should_not_fall_back_to_insert_when_copy_already_loaded() {
    // #16 回归守护：COPY 成功入库后的失败（行数查询失败）必须原样上抛，
    // 回落 INSERT 会把本地表灌成两倍行数
    let duck = FakeCopyDuck::broken(5);
    let (csv, dirs) = csv_fixture("loaded-count-fail", &["a,1"]);
    let fast = GaussConn::finalize_copystream(&duck, "t", 0, &csv, 1);
    assert!(fast.is_err(), "入库后失败必须报错，不得吞成成功");
    let fast = fast.unwrap_err();
    assert!(fast.loaded, "行数查询失败发生在入库后，必须标记 loaded");
    assert!(fast.err.to_string().starts_with("[ENV-0020]"), "{fast:?}");
    // 关键断言：该失败形态下绝不触发 INSERT 回落
    let insert_ran = std::cell::RefCell::new(false);
    let out = GaussConn::apply_fast_failure(fast, || {
        insert_ran.replace(true);
        Ok(5)
    });
    assert!(out.is_err(), "loaded 失败不得走 INSERT 回落：{out:?}");
    assert!(!insert_ran.into_inner(), "INSERT 路径不得被执行");
    let _ = dirs.iter().try_for_each(std::fs::remove_dir_all);
}

#[test]
fn should_match_appended_row_delta_on_checkpointed_table() {
    // DuckDB 1.5.5：已 checkpoint 的非空表上 `count(*)` 规划为
    // COLUMN_DATA_SCAN（读落盘行组基数）。`prepare_cached` 复用物化前的
    // 计划时，追加后的 count 仍是旧基数，差值 0，交叉核对误报 ENV-0020。
    // 数据已经入库。空表第一次装入不走这条计划，所以只有第二次追加暴露。
    let dir = tempfile::tempdir().expect("临时库目录");
    let db = dir.path().join("appended.duckdb");
    {
        let ex = crate::sql::DuckExecutor::open(db.to_str().expect("路径 utf-8")).expect("建库");
        ex.execute("CREATE TABLE mid_t(bcrq VARCHAR)", &BindMap::new())
            .expect("建表");
        ex.execute(
            "INSERT INTO mid_t SELECT '20260105' FROM range(20)",
            &BindMap::new(),
        )
        .expect("灌入已落盘的基线行");
    }
    let ex = crate::sql::DuckExecutor::open(db.to_str().expect("路径 utf-8")).expect("重开库");
    let before = GaussConn::local_count(&ex, "mid_t", CountAt::BeforeLoad).expect("物化前行数");
    assert_eq!(before, 20, "checkpoint 后的基线行数");
    let csv = dir.path().join("append.csv");
    let mut body = String::from("bcrq\n");
    for _ in 0..7 {
        body.push_str("20260106\n");
    }
    std::fs::write(&csv, &body).expect("写追加 CSV");
    let path = csv.display().to_string().replace('\'', "''");
    ex.execute(
        &format!(
            "COPY mid_t FROM '{path}' (FORMAT CSV, HEADER true, DELIMITER ',', \
             QUOTE '\"', ESCAPE '\"', NULLSTR '\\N')"
        ),
        &BindMap::new(),
    )
    .expect("COPY 追加");
    let out = GaussConn::finalize_copystream(&ex, "mid_t", before, &csv, 7)
        .unwrap_or_else(|fast| panic!("追加后行数差必须等于 CSV 行数：{}", fast.err));
    assert_eq!(out.rows, 7);
    assert_eq!(out.mode, MaterializeMode::CopyStream);
    assert!(out.degraded.is_none());
}

#[test]
fn should_err_loaded_when_csv_rows_mismatch_loaded_rows() {
    // 设计 §4 第 4 项：CSV 数据行数 vs 本地行数差值交叉核对——部分加载/
    // 重复加载的唯一独立哨兵
    let duck = FakeCopyDuck::loaded(7);
    let (csv, dirs) = csv_fixture("row-mismatch", &["a,1", "b,2"]);
    let fast = GaussConn::finalize_copystream(&duck, "t", 0, &csv, 2);
    let err = fast.expect_err("行数不一致必须报错").err;
    let text = err.to_string();
    assert!(text.contains("行数交叉核对失败"), "{text}");
    assert!(text.contains("部分加载/重复加载嫌疑"), "{text}");
    let _ = dirs.iter().try_for_each(std::fs::remove_dir_all);
}

#[test]
fn should_keep_file_and_succeed_when_csv_cleanup_fails() {
    // 设计 §3.1：清理失败不是致命错误——保留文件、正常返回 CopyStream
    // （Unix 下以只读目录制造 remove_file 失败；Windows 无此口径的等价
    // 制造手段，测试不跑）
    use std::os::unix::fs::PermissionsExt;
    // 行数与 CSV 数据行数对齐（1 行），让失败点落在清理而不是行数核对
    let duck = FakeCopyDuck::loaded(1);
    let (csv, dirs) = csv_fixture("cleanup-fail", &["a,1"]);
    let dir = &dirs[0];
    let mut ro = dir
        .as_path()
        .metadata()
        .expect("读夹具目录权限")
        .permissions();
    ro.set_mode(0o555);
    std::fs::set_permissions(dir, ro).expect("置只读目录");
    let out = GaussConn::finalize_copystream(&duck, "t", 0, &csv, 1);
    let mut rw = dir
        .as_path()
        .metadata()
        .expect("读夹具目录权限")
        .permissions();
    rw.set_mode(0o755);
    std::fs::set_permissions(dir, rw).expect("恢复目录权限");
    let out = out.expect("清理失败必须降级为成功");
    assert_eq!(out.mode, MaterializeMode::CopyStream);
    assert_eq!(out.rows, 1);
    assert!(out.degraded.is_none(), "快路径成功不得带降级原因");
    assert!(csv.exists(), "清理失败必须保留 CSV 供诊断");
    let _ = dirs.iter().try_for_each(std::fs::remove_dir_all);
}

#[test]
fn should_fall_back_with_degraded_reason_before_load_fails() {
    // #17：入库前失败回落 INSERT，降级原因随 degraded 带出，不静默
    let fast = FastPathFailure {
        err: EngineError::env(20, "DuckDB COPY FROM x 失败".to_string()),
        loaded: false,
    };
    let insert_sql = RefCell::new(Vec::new());
    let out = GaussConn::apply_fast_failure(fast, || {
        insert_sql
            .borrow_mut()
            .push("INSERT INTO t (c) VALUES (1)".to_string());
        Ok(3)
    })
    .expect("入库前失败应成功回落");
    assert_eq!(out.mode, MaterializeMode::InsertBatch);
    assert_eq!(out.rows, 3);
    let reason = out.degraded.expect("回落必须携带降级原因");
    // 降级原因 = 快路径失败的原始错误呈现（Display），逐字不加工
    assert!(reason.contains("DuckDB COPY"), "{reason}");
    assert_eq!(insert_sql.borrow().len(), 1, "回落必须真的执行 INSERT");
}

// ---- #20-A：显式逃生门 mode = "insert_batch" 直接跳过 COPY STREAM ----

#[test]
fn should_skip_copystream_and_not_mark_degraded_when_mode_is_insert_batch() {
    let copy_called = RefCell::new(false);
    let insert_called = RefCell::new(false);
    let mut state = ();
    let out = GaussConn::dispatch_materialize(
        &mut state,
        MaterializeMode::InsertBatch,
        |_| {
            copy_called.replace(true);
            Err(FastPathFailure {
                err: EngineError::env(20, "不应执行 COPY STREAM".to_string()),
                loaded: false,
            })
        },
        |_| {
            insert_called.replace(true);
            Ok(4)
        },
    )
    .expect("显式 insert_batch 应成功");
    assert!(!copy_called.into_inner(), "显式逃生门不得尝试 COPY STREAM");
    assert!(insert_called.into_inner(), "必须走 INSERT 批量路径");
    assert_eq!(out.mode, MaterializeMode::InsertBatch);
    assert_eq!(out.rows, 4);
    assert!(
        out.degraded.is_none(),
        "显式指定 insert_batch 不是降级，degraded 必须为 None：{out:?}"
    );
}

#[test]
fn should_propagate_insert_error_directly_without_fallback_wrapper_when_mode_is_insert_batch() {
    let mut state = ();
    let err = GaussConn::dispatch_materialize(
        &mut state,
        MaterializeMode::InsertBatch,
        |_| unreachable!("显式 insert_batch 不得尝试快路径"),
        |_| {
            Err(EngineError::env(
                20,
                "gaussdb: 42P01 源表不存在".to_string(),
            ))
        },
    )
    .expect_err("INSERT 失败必须原样上抛");
    let text = err.to_string();
    assert!(text.starts_with("[ENV-0020]"), "{text}");
    assert!(text.contains("42P01"), "{text}");
    assert!(
        !text.contains("快路径失败"),
        "显式 insert_batch 失败不得套用快路径降级文案：{text}"
    );
}

// ---- 行数哨兵：字节级计数（编码无关，评审 P1 守护） ----

fn count_bytes(chunks: &[&[u8]]) -> usize {
    let mut c = CsvRecordCounter::default();
    for chunk in chunks {
        c.feed(chunk);
    }
    c.finish().expect("计数成功")
}

#[test]
fn should_count_csv_records_byte_level_quote_aware() {
    // 引号翻倍与内嵌换行不得多计；跨 chunk 喂入与单块等价
    let body = b"a,b\n\"x,y\n,z\",1\n\"say \"\"hi\"\"\",2\n";
    let split = body.len() / 2;
    assert_eq!(count_bytes(&[body]), 2);
    assert_eq!(count_bytes(&[&body[..split], &body[split..]]), 2);
}

#[test]
fn should_count_non_utf8_csv_bytes_quote_aware() {
    // 评审 P1 守护：SQL_ASCII/GBK 源端原样落字节（0xD6 0xD0 = GBK「中」，
    // 尾字节 ≥0x40），ASCII 定界符不可能落在多字节序列内部——引号感知
    // 计数不受编码影响，含内嵌换行的字段照常不拆
    let body = b"v,amt\n\"\xD6\xD0\xB9\xFA\",1\n\"\xC3\xF7\nx\",2\n";
    assert_eq!(count_bytes(&[body]), 2);
}

#[test]
fn should_err_when_csv_stream_is_empty() {
    let err = CsvRecordCounter::default()
        .finish()
        .expect_err("空流必须报错");
    assert!(err.to_string().contains("ENV-0020"), "{err}");
}

// ---- #21-4：parallel 前置条件在 release 下同样生效 ----

#[test]
#[should_panic(expected = "一一对应")]
fn should_panic_when_executor_count_mismatches_tables() {
    // debug_assert 只在 debug 生效；公共 API 的前置条件必须硬断言
    let executors: Vec<FakeCopyDuck> = Vec::new();
    let _ = crate::io::materialize_parallel(
        1,
        vec!["t1".to_string()],
        Path::new("."),
        || unreachable!("断言先于连接发生"),
        executors,
    );
}

/// 源连接失败即可：物化的错误路径不需要真实 GaussDB，仍覆盖调度、
/// 回调与结果聚合三条接缝。
fn failing_source() -> Result<GaussConn, EngineError> {
    Err(EngineError::env(20, "注入：无源连接".to_string()))
}

#[test]
fn should_call_progress_once_per_table_in_completion_order() {
    let tables = vec!["t_a".to_string(), "t_b".to_string(), "t_c".to_string()];
    let executors: Vec<FakeCopyDuck> = (0..3).map(|_| FakeCopyDuck::loaded(0)).collect();
    let mut seen = Vec::new();
    let out = materialize_parallel_with_progress(
        MaterializeBatch {
            jobs: 2,
            tables,
            workdir: Path::new("."),
            modes: BTreeMap::new(),
        },
        failing_source,
        executors,
        |k, total, item| seen.push((k, total, item.0.clone())),
    );
    assert_eq!(out.len(), 3, "结果按输入表数返回");
    assert!(out.iter().all(|(_, r)| r.is_err()));
    // 完成序：k 必须恰好是 1..=total，各一次
    let ks: Vec<usize> = seen.iter().map(|(k, _, _)| *k).collect();
    assert_eq!(ks, vec![1, 2, 3]);
    assert!(seen.iter().all(|(_, total, _)| *total == 3));
}

#[test]
fn should_materialize_every_table_on_second_call_in_same_process() {
    // F1 守护：游标必须是每次调用局部新建。进程级 static 会在第二次调用时
    // 停在上次终值，所有表被静默跳过（收 0 条结果且返回成功）。
    let tables = vec!["t_a".to_string(), "t_b".to_string(), "t_c".to_string()];
    for round in 0..2 {
        let executors: Vec<FakeCopyDuck> = (0..3).map(|_| FakeCopyDuck::loaded(0)).collect();
        let out =
            materialize_parallel(2, tables.clone(), Path::new("."), failing_source, executors);
        assert_eq!(out.len(), 3, "第 {} 次调用丢了表: {out:?}", round + 1);
        assert!(out.iter().all(|(_, r)| r.is_err()));
    }
}

#[test]
fn should_isolate_source_failure_from_peer_tables_in_parallel_scheduler() {
    // #20-B 无容器并行隔离守护：单表在源端拉取阶段失败（ENV-0020 42P01）
    // 不得中断其余并行表，返回结果仍按输入表序聚合且保留各表真实通道与错误码。
    let tables = vec![
        "t_ok_1".to_string(),
        "t_src_fail".to_string(),
        "t_ok_2".to_string(),
    ];
    let executors: Vec<FakeCopyDuck> = (0..3).map(|_| FakeCopyDuck::loaded(0)).collect();
    let mut progress_ks = Vec::new();
    let out = run_parallel_tasks(
        2,
        tables,
        executors,
        |table, _duck| match table {
            "t_ok_1" => Ok(MaterializeOutcome {
                rows: 2,
                mode: MaterializeMode::CopyStream,
                degraded: None,
            }),
            "t_src_fail" => Err(EngineError::env(
                20,
                "gaussdb: 42P01 relation \"t_src_fail\" does not exist (ERROR)".to_string(),
            )),
            "t_ok_2" => Ok(MaterializeOutcome {
                rows: 3,
                mode: MaterializeMode::InsertBatch,
                degraded: None,
            }),
            other => unreachable!("unexpected table {other}"),
        },
        |k, total, _| {
            assert_eq!(total, 3);
            progress_ks.push(k);
        },
    );
    assert_eq!(progress_ks, vec![1, 2, 3]);
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].0, "t_ok_1");
    assert_eq!(out[0].1.as_ref().unwrap().rows, 2);
    assert_eq!(out[0].1.as_ref().unwrap().mode, MaterializeMode::CopyStream);
    assert_eq!(out[1].0, "t_src_fail");
    let err = out[1].1.as_ref().unwrap_err().to_string();
    assert!(
        err.starts_with("[ENV-0020]"),
        "源端失败不得伪装为本地缺表：{err}"
    );
    assert!(err.contains("42P01"), "{err}");
    assert_eq!(out[2].0, "t_ok_2");
    assert_eq!(out[2].1.as_ref().unwrap().rows, 3);
    assert_eq!(
        out[2].1.as_ref().unwrap().mode,
        MaterializeMode::InsertBatch
    );
}
