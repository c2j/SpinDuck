//! Duplicate hybrid（#65 尾注独立正确性议题）回归测试：
//! 覆盖批写段 lookup 赋值回写 `Frame`（含精确 `NULL` 值语义）与段级 `miss_outs`
//! 游标保序回填，逐值比对 `SetOriented::BatchAtomic` vs `SetOriented::Off` 的
//! 结果表行、精确插入行序、异常行 carryover 值与循环后 OUT 参数，并显式区分
//! 真正进入 duplicate hybrid 批写的形态与被既有 `mixed` 守卫拒绝的 `Skipped` 形态。

#![cfg(feature = "native")]

use spinduck_core::catalog::CallResult;
use spinduck_core::exec::{BindMap, ExecOutcome, RowStream, SqlExecutor};
use spinduck_core::ir::set_oriented::{SetOrientedMode, SkipReason, Status};
use spinduck_core::value::SpinValue;
use spinduck_core::{DuckExecutor, Engine, EngineError, RuleRegistry};
use std::cell::RefCell;
use std::rc::Rc;

struct SqlRecorder {
    inner: DuckExecutor,
    queries: Rc<RefCell<Vec<String>>>,
    executes: Rc<RefCell<Vec<String>>>,
}

impl SqlExecutor for SqlRecorder {
    fn query(&self, sql: &str, binds: &BindMap) -> Result<RowStream, EngineError> {
        self.queries.borrow_mut().push(sql.to_string());
        self.inner.query(sql, binds)
    }

    fn execute(&self, sql: &str, binds: &BindMap) -> Result<ExecOutcome, EngineError> {
        self.executes.borrow_mut().push(sql.to_string());
        self.inner.execute(sql, binds)
    }
}

struct Fixture {
    eng: Engine,
    queries: Rc<RefCell<Vec<String>>>,
    executes: Rc<RefCell<Vec<String>>>,
}

struct RunOutput {
    fx: Fixture,
    res: CallResult,
    rows: Vec<Vec<SpinValue>>,
}

fn run_mode(
    mode: SetOrientedMode,
    ddl_and_seeds: &[&str],
    routine_sql: &str,
    name: &str,
    args: &[SpinValue],
) -> RunOutput {
    let queries = Rc::new(RefCell::new(Vec::new()));
    let executes = Rc::new(RefCell::new(Vec::new()));
    let rec = SqlRecorder {
        inner: DuckExecutor::open_in_memory().unwrap(),
        queries: queries.clone(),
        executes: executes.clone(),
    };
    let mut eng = Engine::new(Box::new(rec), RuleRegistry::default());
    eng.batch_commit = false;
    for sql in ddl_and_seeds {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    eng.register(routine_sql).unwrap();
    eng.set_oriented = mode;
    queries.borrow_mut().clear();
    executes.borrow_mut().clear();
    let res = eng.call(name, args).unwrap();
    let rows = eng
        .ex
        .query(
            "SELECT seq, security_id, kind, tag FROM dst_rows ORDER BY rowid",
            &BindMap::new(),
        )
        .unwrap()
        .fetch_many(1024);
    RunOutput {
        fx: Fixture {
            eng,
            queries,
            executes,
        },
        res,
        rows,
    }
}

fn base_ddl(bond_rows: &[&str], cur_rows: &[&str]) -> Vec<String> {
    let mut stmts = vec![
        "CREATE TABLE sys_dummy AS SELECT 1 AS x".to_string(),
        "CREATE TABLE cur_rows(seq INTEGER, security_id VARCHAR, tag VARCHAR)".to_string(),
        "CREATE TABLE bond_para(security_id VARCHAR, bond_kind VARCHAR)".to_string(),
        "CREATE TABLE miss_para(security_id VARCHAR, miss_kind VARCHAR)".to_string(),
        "CREATE TABLE dst_rows(seq INTEGER, security_id VARCHAR, kind VARCHAR, tag VARCHAR)"
            .to_string(),
    ];
    if !bond_rows.is_empty() {
        stmts.push(format!(
            "INSERT INTO bond_para VALUES {}",
            bond_rows.join(",")
        ));
    }
    if !cur_rows.is_empty() {
        stmts.push(format!(
            "INSERT INTO cur_rows VALUES {}",
            cur_rows.join(",")
        ));
    }
    stmts
}

fn as_refs(stmts: &[String]) -> Vec<&str> {
    stmts.iter().map(String::as_str).collect()
}

fn sv_s(v: &str) -> SpinValue {
    SpinValue::Str(v.into())
}

const PROC_SINGLE: &str = "\
CREATE OR REPLACE PROCEDURE proc_dup_single(p_o_msg OUT VARCHAR2) IS
  v_kind VARCHAR2(16) := 'INIT';
BEGIN
  p_o_msg := '0';
  FOR r IN SELECT seq, security_id, tag FROM cur_rows ORDER BY seq LOOP
    BEGIN
      SELECT bond_kind INTO v_kind
        FROM bond_para
       WHERE security_id = r.security_id;
    EXCEPTION
      WHEN no_data_found THEN
        p_o_msg := 'no:' || r.security_id;
      WHEN too_many_rows THEN
        p_o_msg := 'dup:' || r.security_id || ':' || COALESCE(v_kind, '<NULL>');
      WHEN OTHERS THEN
        p_o_msg := 'err:' || r.security_id;
    END;
    INSERT INTO dst_rows(seq, security_id, kind, tag)
      VALUES (r.seq, r.security_id, v_kind, r.tag);
  END LOOP;
END;";

const PROC_MISS_THEN_DUP: &str = "\
CREATE OR REPLACE PROCEDURE proc_miss_then_dup(p_o_msg OUT VARCHAR2) IS
  v_miss VARCHAR2(16) := 'M0';
  v_kind VARCHAR2(16) := 'INIT';
BEGIN
  p_o_msg := '0';
  FOR r IN SELECT seq, security_id, tag FROM cur_rows ORDER BY seq LOOP
    BEGIN
      SELECT miss_kind INTO v_miss
        FROM miss_para
       WHERE security_id = r.security_id;
    EXCEPTION
      WHEN no_data_found THEN
        p_o_msg := 'miss:L1';
      WHEN too_many_rows THEN
        p_o_msg := 'dup1:' || r.security_id;
    END;
    BEGIN
      SELECT bond_kind INTO v_kind
        FROM bond_para
       WHERE security_id = r.security_id;
    EXCEPTION
      WHEN no_data_found THEN
        p_o_msg := 'no2:' || r.security_id;
      WHEN too_many_rows THEN
        p_o_msg := 'dup2:' || r.security_id || ':' || COALESCE(v_kind, '<NULL>');
    END;
    INSERT INTO dst_rows(seq, security_id, kind, tag)
      VALUES (r.seq, r.security_id, v_kind, r.tag);
  END LOOP;
END;";

const PROC_DUP_THEN_MISS: &str = "\
CREATE OR REPLACE PROCEDURE proc_dup_then_miss(
  p_o_msg OUT VARCHAR2,
  p_o_seen OUT VARCHAR2
) IS
  v_kind VARCHAR2(16) := 'INIT';
  v_miss VARCHAR2(16) := 'M0';
BEGIN
  p_o_msg := '0';
  p_o_seen := 'NONE';
  FOR r IN SELECT seq, security_id, tag FROM cur_rows ORDER BY seq LOOP
    BEGIN
      SELECT bond_kind INTO v_kind
        FROM bond_para
       WHERE security_id = r.security_id;
    EXCEPTION
      WHEN no_data_found THEN
        p_o_seen := 'no2';
      WHEN too_many_rows THEN
        p_o_seen := p_o_msg || '|dup2:' || r.security_id || ':' || COALESCE(v_kind, '<NULL>');
        p_o_msg := p_o_seen;
    END;
    BEGIN
      SELECT miss_kind INTO v_miss
        FROM miss_para
       WHERE security_id = r.security_id;
    EXCEPTION
      WHEN no_data_found THEN
        p_o_msg := 'miss:L1';
      WHEN too_many_rows THEN
        p_o_msg := 'dup1:' || r.security_id;
    END;
    INSERT INTO dst_rows(seq, security_id, kind, tag)
      VALUES (r.seq, r.security_id, v_kind, r.tag);
  END LOOP;
END;";

/// 断言真实进入 duplicate hybrid 批写（而非 `Skipped` 或无异常全量批写）。
fn assert_entered_duplicate_hybrid(
    fx: &Fixture,
    expected_segments: usize,
    expected_replays: usize,
) {
    let reports = fx.eng.set_oriented_reports();
    assert_eq!(reports.len(), 1, "应恰有一份集合化报告: {reports:?}");
    let Status::Converted { sql, .. } = &reports[0].status else {
        panic!("必须进入 duplicate hybrid Converted，实际: {reports:?}");
    };
    assert!(
        sql.contains("__SD_HCUR__"),
        "duplicate hybrid 报告 SQL 须为占位符版: {sql}"
    );
    let execs = fx.executes.borrow();
    assert!(
        execs
            .iter()
            .any(|s| s.contains("CREATE OR REPLACE TEMP TABLE __sd_hcur_")),
        "应物化 __sd_hcur_ 临时表: {execs:?}"
    );
    let seg_inserts = execs
        .iter()
        .filter(|s| {
            s.contains("INSERT INTO")
                && s.contains("__sd_hcur_")
                && s.contains("COALESCE(")
                && !s.contains("COALESCE(NULL")
        })
        .count();
    assert_eq!(
        seg_inserts, expected_segments,
        "分段批写 INSERT 次数不符: {execs:?}"
    );
    let replays = fx
        .queries
        .borrow()
        .iter()
        .filter(|q| {
            let u = q.to_ascii_uppercase();
            u.contains("BOND_PARA") && !u.contains("__CNT") && !u.contains("__SD_HCUR_")
        })
        .count();
    assert_eq!(
        replays,
        expected_replays,
        "异常行单行重放 lookup 次数不符: {:?}",
        fx.queries.borrow()
    );
}

#[test]
fn should_sync_frame_carryover_on_hit_duplicate_hit() {
    // 场景 1：hit → duplicate → hit（#65 尾注点名场景）
    let ddl = base_ddl(
        &["('S1','K1')", "('S2','D1')", "('S2','D2')", "('S3','K3')"],
        &["(1,'S1','a')", "(2,'S2','b')", "(3,'S3','c')"],
    );
    let refs = as_refs(&ddl);
    let off = run_mode(
        SetOrientedMode::Off,
        &refs,
        PROC_SINGLE,
        "proc_dup_single",
        &[SpinValue::Null],
    );
    let hyb = run_mode(
        SetOrientedMode::BatchAtomic,
        &refs,
        PROC_SINGLE,
        "proc_dup_single",
        &[SpinValue::Null],
    );

    assert_entered_duplicate_hybrid(&hyb.fx, 2, 1);
    assert_eq!(
        off.rows,
        vec![
            vec![SpinValue::Int(1), sv_s("S1"), sv_s("K1"), sv_s("a")],
            vec![SpinValue::Int(2), sv_s("S2"), sv_s("K1"), sv_s("b")],
            vec![SpinValue::Int(3), sv_s("S3"), sv_s("K3"), sv_s("c")],
        ]
    );
    assert_eq!(hyb.rows, off.rows, "hit→dup→hit 结果行与行序须与 Off 一致");
    assert_eq!(hyb.res.outs, off.res.outs, "hit→dup→hit OUT 须与 Off 一致");
    assert_eq!(hyb.res.outs.get("p_o_msg"), Some(&sv_s("dup:S2:K1")));
}

#[test]
fn should_sync_last_hit_on_hit_then_trailing_duplicate() {
    // 场景 2：hit → hit → duplicate（duplicate 为尾行，多行批写段须回写最后一条 hit）
    let ddl = base_ddl(
        &["('S1','K1')", "('S2','K2')", "('S3','D1')", "('S3','D2')"],
        &["(1,'S1','a')", "(2,'S2','b')", "(3,'S3','c')"],
    );
    let refs = as_refs(&ddl);
    let off = run_mode(
        SetOrientedMode::Off,
        &refs,
        PROC_SINGLE,
        "proc_dup_single",
        &[SpinValue::Null],
    );
    let hyb = run_mode(
        SetOrientedMode::BatchAtomic,
        &refs,
        PROC_SINGLE,
        "proc_dup_single",
        &[SpinValue::Null],
    );

    assert_entered_duplicate_hybrid(&hyb.fx, 1, 1);
    assert_eq!(hyb.rows, off.rows, "hit→dup 结果行与行序须与 Off 一致");
    assert_eq!(hyb.rows[2][2], sv_s("K2"), "尾行 dup 须继承最后 hit 'K2'");
    assert_eq!(hyb.res.outs, off.res.outs, "hit→dup OUT 须与 Off 一致");
    assert_eq!(hyb.res.outs.get("p_o_msg"), Some(&sv_s("dup:S3:K2")));
}

#[test]
fn should_preserve_initial_carryover_on_leading_duplicate_then_hit() {
    // 场景 3：duplicate → hit → hit（duplicate 为首行，后接批写 hit 段）
    let ddl = base_ddl(
        &["('S1','D1')", "('S1','D2')", "('S2','K2')", "('S3','K3')"],
        &["(1,'S1','a')", "(2,'S2','b')", "(3,'S3','c')"],
    );
    let refs = as_refs(&ddl);
    let off = run_mode(
        SetOrientedMode::Off,
        &refs,
        PROC_SINGLE,
        "proc_dup_single",
        &[SpinValue::Null],
    );
    let hyb = run_mode(
        SetOrientedMode::BatchAtomic,
        &refs,
        PROC_SINGLE,
        "proc_dup_single",
        &[SpinValue::Null],
    );

    assert_entered_duplicate_hybrid(&hyb.fx, 1, 1);
    assert_eq!(hyb.rows, off.rows, "dup→hit 结果行与行序须与 Off 一致");
    assert_eq!(hyb.rows[0][2], sv_s("INIT"), "首行 dup 须继承循环外初值");
    assert_eq!(hyb.res.outs, off.res.outs, "dup→hit OUT 须与 Off 一致");
    assert_eq!(hyb.res.outs.get("p_o_msg"), Some(&sv_s("dup:S1:INIT")));
}

#[test]
fn should_skip_single_lookup_mixed_miss_and_duplicate_and_match_off() {
    // 场景 4A：单 lookup 下 hit/miss/duplicate 混排按既有 `mixed` 守卫必须 Skipped
    let cases = [
        (
            "hit_miss_dup_hit",
            vec![
                "(1,'S1','a')",
                "(2,'SM','b')",
                "(3,'SD','c')",
                "(4,'S4','d')",
            ],
            "dup:SD:K1",
        ),
        (
            "hit_dup_miss_hit",
            vec![
                "(1,'S1','a')",
                "(2,'SD','b')",
                "(3,'SM','c')",
                "(4,'S4','d')",
            ],
            "no:SM",
        ),
    ];
    for (label, cur, expected_msg) in cases {
        let ddl = base_ddl(
            &["('S1','K1')", "('SD','D1')", "('SD','D2')", "('S4','K4')"],
            &cur,
        );
        let refs = as_refs(&ddl);
        let off = run_mode(
            SetOrientedMode::Off,
            &refs,
            PROC_SINGLE,
            "proc_dup_single",
            &[SpinValue::Null],
        );
        let ba = run_mode(
            SetOrientedMode::BatchAtomic,
            &refs,
            PROC_SINGLE,
            "proc_dup_single",
            &[SpinValue::Null],
        );

        assert_eq!(
            ba.fx.eng.set_oriented_reports()[0].status,
            Status::Skipped {
                reason: SkipReason::AmbiguousTop1Tie
            },
            "{label}: 单 lookup 含 miss+dup 必须由既有 mixed 守卫拒绝"
        );
        assert_eq!(ba.rows, off.rows, "{label}: 回退行与行序须与 Off 一致");
        assert_eq!(ba.res.outs, off.res.outs, "{label}: OUT 须与 Off 一致");
        assert_eq!(ba.res.outs.get("p_o_msg"), Some(&sv_s(expected_msg)));
    }
}

#[test]
fn should_not_overwrite_later_duplicate_out_with_miss_outs_in_hybrid() {
    // 场景 4B-1（缺陷 2 真实进入 duplicate hybrid）：
    // L1 全 miss（非空 miss_out='miss:L1'）+ L2 hit/dup（非空 exc_guard）。
    // 子例 1（hit → dup）：末行 dup 晚于 L1 miss，最终 OUT 必须为 'dup2:S2:K1'。
    let ddl1 = base_ddl(
        &["('S1','K1')", "('S2','D1')", "('S2','D2')"],
        &["(1,'S1','a')", "(2,'S2','b')"],
    );
    let r1 = as_refs(&ddl1);
    let off1 = run_mode(
        SetOrientedMode::Off,
        &r1,
        PROC_MISS_THEN_DUP,
        "proc_miss_then_dup",
        &[SpinValue::Null],
    );
    let hyb1 = run_mode(
        SetOrientedMode::BatchAtomic,
        &r1,
        PROC_MISS_THEN_DUP,
        "proc_miss_then_dup",
        &[SpinValue::Null],
    );
    assert_entered_duplicate_hybrid(&hyb1.fx, 1, 1);
    assert_eq!(
        hyb1.res.outs, off1.res.outs,
        "末行 dup OUT 不得被 miss_outs 覆盖"
    );
    assert_eq!(hyb1.res.outs.get("p_o_msg"), Some(&sv_s("dup2:S2:K1")));
    assert_eq!(hyb1.rows, off1.rows);

    // 子例 2（hit → dup → hit）：尾段 hit 行的 L1 miss 晚于行 2 的 L2 dup，最终 OUT='miss:L1'。
    let ddl2 = base_ddl(
        &["('S1','K1')", "('S2','D1')", "('S2','D2')", "('S3','K3')"],
        &["(1,'S1','a')", "(2,'S2','b')", "(3,'S3','c')"],
    );
    let r2 = as_refs(&ddl2);
    let off2 = run_mode(
        SetOrientedMode::Off,
        &r2,
        PROC_MISS_THEN_DUP,
        "proc_miss_then_dup",
        &[SpinValue::Null],
    );
    let hyb2 = run_mode(
        SetOrientedMode::BatchAtomic,
        &r2,
        PROC_MISS_THEN_DUP,
        "proc_miss_then_dup",
        &[SpinValue::Null],
    );
    assert_entered_duplicate_hybrid(&hyb2.fx, 2, 1);
    assert_eq!(hyb2.rows, off2.rows);
    assert_eq!(hyb2.res.outs, off2.res.outs);
    assert_eq!(hyb2.res.outs.get("p_o_msg"), Some(&sv_s("miss:L1")));
}

#[test]
fn should_sync_earlier_segment_miss_out_before_later_duplicate_replay() {
    // 场景 4B-2：L2(hit/dup) 在前、L1(全 miss) 在后，行 1 批写段的 L1 miss_out 须在
    // 行 2 重放 L2 dup 之前同步到 Frame，使 L2 处理器读到 'miss:L1' 而非初值 '0'。
    let ddl = base_ddl(
        &["('S1','K1')", "('S2','D1')", "('S2','D2')"],
        &["(1,'S1','a')", "(2,'S2','b')"],
    );
    let refs = as_refs(&ddl);
    let args = [SpinValue::Null, SpinValue::Null];
    let off = run_mode(
        SetOrientedMode::Off,
        &refs,
        PROC_DUP_THEN_MISS,
        "proc_dup_then_miss",
        &args,
    );
    let hyb = run_mode(
        SetOrientedMode::BatchAtomic,
        &refs,
        PROC_DUP_THEN_MISS,
        "proc_dup_then_miss",
        &args,
    );

    assert_entered_duplicate_hybrid(&hyb.fx, 1, 1);
    assert_eq!(hyb.rows, off.rows);
    assert_eq!(hyb.res.outs, off.res.outs);
    assert_eq!(
        hyb.res.outs.get("p_o_seen"),
        Some(&sv_s("miss:L1|dup2:S2:K1"))
    );
    assert_eq!(hyb.res.outs.get("p_o_msg"), Some(&sv_s("miss:L1")));
}

#[test]
fn should_write_back_null_hit_value_before_duplicate() {
    // 场景 5：hit(NULL 值) → duplicate（含先非空 hit 再 NULL hit → duplicate）
    let cases = [
        (
            "single_null_hit_then_dup",
            vec!["('S1',NULL)", "('S2','D1')", "('S2','D2')"],
            vec!["(1,'S1','a')", "(2,'S2','b')"],
            1usize,
        ),
        (
            "non_null_then_null_hit_then_dup",
            vec!["('S1','K1')", "('S2',NULL)", "('S3','D1')", "('S3','D2')"],
            vec!["(1,'S1','a')", "(2,'S2','b')", "(3,'S3','c')"],
            2usize,
        ),
    ];
    for (label, bond, cur, dup_idx) in cases {
        let ddl = base_ddl(&bond, &cur);
        let refs = as_refs(&ddl);
        let off = run_mode(
            SetOrientedMode::Off,
            &refs,
            PROC_SINGLE,
            "proc_dup_single",
            &[SpinValue::Null],
        );
        let hyb = run_mode(
            SetOrientedMode::BatchAtomic,
            &refs,
            PROC_SINGLE,
            "proc_dup_single",
            &[SpinValue::Null],
        );

        assert_entered_duplicate_hybrid(&hyb.fx, 1, 1);
        assert_eq!(hyb.rows, off.rows, "{label}: 行与行序须与 Off 一致");
        assert_eq!(
            hyb.rows[dup_idx][2],
            SpinValue::Null,
            "{label}: dup carryover 须为精确 NULL"
        );
        assert_eq!(hyb.res.outs, off.res.outs, "{label}: OUT 须与 Off 一致");
    }
}

#[test]
fn should_sync_each_segment_across_interleaved_duplicates() {
    // 场景 6：多异常交错 hit1 → dup1 → hit2 → dup2 → hit3
    let ddl = base_ddl(
        &[
            "('S1','K1')",
            "('S2','D1')",
            "('S2','D2')",
            "('S3','K3')",
            "('S4','E1')",
            "('S4','E2')",
            "('S5','K5')",
        ],
        &[
            "(1,'S1','a')",
            "(2,'S2','b')",
            "(3,'S3','c')",
            "(4,'S4','d')",
            "(5,'S5','e')",
        ],
    );
    let refs = as_refs(&ddl);
    let off = run_mode(
        SetOrientedMode::Off,
        &refs,
        PROC_SINGLE,
        "proc_dup_single",
        &[SpinValue::Null],
    );
    let hyb = run_mode(
        SetOrientedMode::BatchAtomic,
        &refs,
        PROC_SINGLE,
        "proc_dup_single",
        &[SpinValue::Null],
    );

    assert_entered_duplicate_hybrid(&hyb.fx, 3, 2);
    assert_eq!(
        off.rows,
        vec![
            vec![SpinValue::Int(1), sv_s("S1"), sv_s("K1"), sv_s("a")],
            vec![SpinValue::Int(2), sv_s("S2"), sv_s("K1"), sv_s("b")],
            vec![SpinValue::Int(3), sv_s("S3"), sv_s("K3"), sv_s("c")],
            vec![SpinValue::Int(4), sv_s("S4"), sv_s("K3"), sv_s("d")],
            vec![SpinValue::Int(5), sv_s("S5"), sv_s("K5"), sv_s("e")],
        ]
    );
    assert_eq!(hyb.rows, off.rows, "多异常交错结果行与行序须与 Off 一致");
    assert_eq!(hyb.res.outs, off.res.outs, "最终 OUT 须与 Off 一致");
    assert_eq!(hyb.res.outs.get("p_o_msg"), Some(&sv_s("dup:S4:K3")));
}
