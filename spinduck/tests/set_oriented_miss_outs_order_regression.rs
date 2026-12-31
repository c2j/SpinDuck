//! 同目标双 `miss_outs` 跨 `filter_on_miss` 按 `(rn, pc)` 保序回归（CE1）：
//! 同一 OUT 变量被多个 NO_DATA_FOUND 处理器赋值（L1 在前、L3 在后），中间夹
//! 跳行门控查找时，最终生效值须按字典序最大 `(cursor_rn, stmt_pc)` 胜出——
//! 游标行号靠后者胜出，同行内语句 pc 靠后者胜出。逐值对账
//! `SetOriented::BatchAtomic` vs `SetOriented::Off` 的结果表行、行序与 OUT 参数，
//! 并显式断言真正进入非 hybrid 普通 `Converted` 或 duplicate hybrid 批写。

#![cfg(feature = "native")]

use spinduck_core::catalog::CallResult;
use spinduck_core::exec::{BindMap, ExecOutcome, RowStream, SqlExecutor};
use spinduck_core::ir::set_oriented::{SetOrientedMode, Status};
use spinduck_core::value::SpinValue;
use spinduck_core::{DuckExecutor, Engine, EngineError, RuleRegistry};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::LazyLock;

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

/// 维表与游标源种子（每测新建，不共享可变 fixture）。
struct Seeds {
    bond: Vec<&'static str>,
    gate: Vec<&'static str>,
    miss: Vec<&'static str>,
    miss3: Vec<&'static str>,
    cur: Vec<&'static str>,
}

fn insert_rows(table: &str, rows: &[&'static str], stmts: &mut Vec<String>) {
    if !rows.is_empty() {
        stmts.push(format!("INSERT INTO {table} VALUES {}", rows.join(",")));
    }
}

fn ddl(seeds: &Seeds) -> Vec<String> {
    let mut stmts = vec![
        "CREATE TABLE sys_dummy AS SELECT 1 AS x".to_string(),
        "CREATE TABLE cur_rows(seq INTEGER, security_id VARCHAR, tag VARCHAR)".to_string(),
        "CREATE TABLE bond_para(security_id VARCHAR, bond_kind VARCHAR)".to_string(),
        "CREATE TABLE gate_para(security_id VARCHAR, gate_kind VARCHAR)".to_string(),
        "CREATE TABLE miss_para(security_id VARCHAR, miss_kind VARCHAR)".to_string(),
        "CREATE TABLE miss3_para(security_id VARCHAR, m3_kind VARCHAR)".to_string(),
        "CREATE TABLE dst_rows(seq INTEGER, security_id VARCHAR, kind VARCHAR, tag VARCHAR)"
            .to_string(),
    ];
    insert_rows("bond_para", &seeds.bond, &mut stmts);
    insert_rows("gate_para", &seeds.gate, &mut stmts);
    insert_rows("miss_para", &seeds.miss, &mut stmts);
    insert_rows("miss3_para", &seeds.miss3, &mut stmts);
    insert_rows("cur_rows", &seeds.cur, &mut stmts);
    stmts
}

fn run_mode(
    mode: SetOrientedMode,
    seeds: &Seeds,
    routine_sql: &str,
    name: &str,
    arity: usize,
    batch_commit: bool,
) -> RunOutput {
    let args: Vec<SpinValue> = vec![SpinValue::Null; arity];
    run_mode_args(mode, seeds, routine_sql, name, &args, batch_commit)
}

fn run_mode_args(
    mode: SetOrientedMode,
    seeds: &Seeds,
    routine_sql: &str,
    name: &str,
    args: &[SpinValue],
    batch_commit: bool,
) -> RunOutput {
    let queries = Rc::new(RefCell::new(Vec::new()));
    let executes = Rc::new(RefCell::new(Vec::new()));
    let rec = SqlRecorder {
        inner: DuckExecutor::open_in_memory().unwrap(),
        queries: queries.clone(),
        executes: executes.clone(),
    };
    let mut eng = Engine::new(Box::new(rec), RuleRegistry::default());
    eng.batch_commit = batch_commit;
    for sql in ddl(seeds) {
        eng.ex.execute(&sql, &BindMap::new()).unwrap();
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

/// Off 基线 + BatchAtomic 对账：`(off, on_batch_commit=false, on_batch_commit=true)`。
/// `batch_commit=false` 时任何带 miss_out 的计划都启用混合资格——无 dup 行
/// 即落"空异常集 → 全行批写（物化表版 plan.sql）+ 逐条 miss_out.sql"路径；
/// `batch_commit=true` 关闭混合资格，落纯非 hybrid 普通 SO 路径。
fn off_on_both(
    seeds: &Seeds,
    proc: &str,
    name: &str,
    arity: usize,
) -> (RunOutput, RunOutput, RunOutput) {
    let off = run_mode(SetOrientedMode::Off, seeds, proc, name, arity, false);
    let on = run_mode(
        SetOrientedMode::BatchAtomic,
        seeds,
        proc,
        name,
        arity,
        false,
    );
    let on_commit = run_mode(SetOrientedMode::BatchAtomic, seeds, proc, name, arity, true);
    (off, on, on_commit)
}

/// Off 基线 + duplicate hybrid 对账（`batch_commit=false`）。
fn off_on(seeds: &Seeds, proc: &str, name: &str, arity: usize) -> (RunOutput, RunOutput) {
    let off = run_mode(SetOrientedMode::Off, seeds, proc, name, arity, false);
    let on = run_mode(
        SetOrientedMode::BatchAtomic,
        seeds,
        proc,
        name,
        arity,
        false,
    );
    (off, on)
}

fn sv_s(v: &str) -> SpinValue {
    SpinValue::Str(v.into())
}

fn row(seq: i64, sid: &str, kind: &str, tag: &str) -> Vec<SpinValue> {
    vec![SpinValue::Int(seq), sv_s(sid), sv_s(kind), sv_s(tag)]
}

fn converted_sql(fx: &Fixture) -> String {
    let reports = fx.eng.set_oriented_reports();
    assert_eq!(reports.len(), 1, "应恰有一份集合化报告: {reports:?}");
    let Status::Converted { sql, .. } = &reports[0].status else {
        panic!("必须进入 Converted，实际: {reports:?}");
    };
    sql.clone()
}

/// 异常行单行重放次数（不含 `__cnt`/`__sd_hcur_` 的 `bond_para` 逐行查找）。
fn replay_count(fx: &Fixture) -> usize {
    fx.queries
        .borrow()
        .iter()
        .filter(|q| {
            let u = q.to_ascii_uppercase();
            u.contains("BOND_PARA") && !u.contains("__CNT") && !u.contains("__SD_HCUR_")
        })
        .count()
}

/// 执行语句按谓词计数。
fn count_execs(fx: &Fixture, pred: impl Fn(&str) -> bool) -> usize {
    fx.executes.borrow().iter().filter(|s| pred(s)).count()
}

fn has_hcur_create(fx: &Fixture) -> bool {
    count_execs(fx, |s| {
        s.contains("CREATE OR REPLACE TEMP TABLE __sd_hcur_")
    }) > 0
}

/// 断言真实进入"空异常集 → 全行批写"路径（混合资格开启但无 dup 行）：
/// 恰一条引用 `__sd_hcur_` 的全范围批写 INSERT（`COALESCE(NULL` 段谓词），
/// 零次单行重放；miss_out 走非 hybrid 的 `miss_out.sql` 逐条回填。
fn assert_entered_full_range_batch(fx: &Fixture) {
    converted_sql(fx);
    let execs = fx.executes.borrow();
    assert!(has_hcur_create(fx), "应物化 __sd_hcur_ 临时表: {execs:?}");
    let inserts = count_execs(fx, |s| s.contains("INSERT INTO"));
    assert_eq!(inserts, 1, "应恰有一条全行批写 INSERT: {execs:?}");
    let full_range = count_execs(fx, |s| {
        s.contains("INSERT INTO") && s.contains("__sd_hcur_") && s.contains("COALESCE(NULL")
    });
    assert_eq!(full_range, 1, "全行批写须读物化表且段谓词无界: {execs:?}");
    assert_eq!(replay_count(fx), 0, "空异常集不得有单行重放");
}

/// 断言真实进入纯非 hybrid 普通 SO `Converted`（`batch_commit=true` 关闭混合
/// 资格）：恰一条 `WITH sd_cur AS` 集合批写 INSERT、无 `__sd_hcur_` 引用、
/// 零次单行重放。
fn assert_entered_pure_non_hybrid(fx: &Fixture) {
    let sql = converted_sql(fx);
    assert!(
        !sql.contains("__sd_hcur_") && !sql.contains("__SD_HCUR__"),
        "纯非 hybrid 报告 SQL 不得引用混合物化表: {sql}"
    );
    assert_eq!(count_execs(fx, |s| s.contains("__sd_hcur_")), 0);
    let batch_inserts = count_execs(fx, |s| {
        s.contains("INSERT INTO") && s.contains("WITH sd_cur AS")
    });
    assert_eq!(batch_inserts, 1, "应恰有一条集合批写 INSERT");
    assert_eq!(replay_count(fx), 0, "纯非 hybrid 不得有单行重放");
}

/// 断言真实进入 duplicate hybrid 批写：占位符版报告 SQL + `__sd_hcur_` 物化
/// + 指定条数的段批写 INSERT 与异常行单行重放。
fn assert_entered_duplicate_hybrid(fx: &Fixture, segments: usize, replays: usize) {
    let sql = converted_sql(fx);
    assert!(
        sql.contains("__SD_HCUR__"),
        "duplicate hybrid 报告 SQL 须为占位符版: {sql}"
    );
    assert!(has_hcur_create(fx), "应物化 __sd_hcur_ 临时表");
    let seg_inserts = count_execs(fx, |s| {
        s.contains("INSERT INTO") && s.contains("__sd_hcur_")
    });
    assert_eq!(seg_inserts, segments, "分段批写 INSERT 次数不符");
    assert_eq!(
        replay_count(fx),
        replays,
        "异常行单行重放 lookup 次数不符: {:?}",
        fx.queries.borrow()
    );
}

/// 纯非 hybrid 两条路径（全行批写 / batch_commit）共用的对账断言。
fn assert_plain_matches_off(
    off: &RunOutput,
    on: &RunOutput,
    on_commit: &RunOutput,
    off_rows: Vec<Vec<SpinValue>>,
    off_outs: &[(&str, &str)],
) {
    assert_eq!(off.rows, off_rows, "Off 基线结果行");
    for (k, v) in off_outs {
        assert_eq!(off.res.outs.get(*k), Some(&sv_s(v)), "Off 基线 OUT {k}");
    }
    for (label, on) in [("全行批写", on), ("batch_commit 纯非 hybrid", on_commit)] {
        assert_eq!(on.rows, off.rows, "{label}: 结果行与行序须与 Off 一致");
        assert_eq!(on.res.outs, off.res.outs, "{label}: OUT 须与 Off 一致");
    }
}

/// CE1 骨架规格：两个 no_data_found 处理器赋值分居跳行门控两侧。
struct ProcSpec {
    name: &'static str,
    params: &'static str,
    /// 循环前 OUT 初值语句。
    init: &'static str,
    /// L1（门控前）no_data_found 处理器赋值语句。
    l1: &'static str,
    /// L2 处理器赋值目标变量（`no2:`/`dup2:` 前缀）。
    l2: &'static str,
    /// L3（门控后）no_data_found 处理器赋值语句。
    l3: &'static str,
}

/// L1 miss → L2 bond(dup handler) → gate(filter_on_miss) → L3 miss → INSERT：
/// `INSERT` 写 `v_kind`（L2 命中值/carryover）与 `v_gate`（门控命中值）。
fn proc_l1_gate_l3(s: ProcSpec) -> String {
    format!(
        "CREATE OR REPLACE PROCEDURE {name}({params}) IS \
         v_miss VARCHAR2(16) := 'M0'; v_kind VARCHAR2(16) := 'INIT'; \
         v_gate VARCHAR2(16) := 'G0'; v_m3 VARCHAR2(16) := 'X0'; \
         BEGIN {init} \
         FOR r IN SELECT seq, security_id, tag FROM cur_rows ORDER BY seq LOOP \
         BEGIN \
         SELECT miss_kind INTO v_miss FROM miss_para WHERE security_id = r.security_id; \
         EXCEPTION WHEN no_data_found THEN {l1}; END; \
         BEGIN \
         SELECT bond_kind INTO v_kind FROM bond_para WHERE security_id = r.security_id; \
         EXCEPTION WHEN no_data_found THEN {l2} := 'no2:' || r.security_id; \
         WHEN too_many_rows THEN {l2} := 'dup2:' || r.security_id; END; \
         BEGIN \
         SELECT gate_kind INTO v_gate FROM gate_para WHERE security_id = r.security_id; \
         EXCEPTION WHEN OTHERS THEN CONTINUE; END; \
         BEGIN \
         SELECT m3_kind INTO v_m3 FROM miss3_para WHERE security_id = r.security_id; \
         EXCEPTION WHEN no_data_found THEN {l3}; END; \
         INSERT INTO dst_rows(seq, security_id, kind, tag) \
           VALUES (r.seq, r.security_id, v_kind, v_gate); \
         END LOOP; END;",
        name = s.name,
        params = s.params,
        init = s.init,
        l1 = s.l1,
        l2 = s.l2,
        l3 = s.l3,
    )
}

/// 同目标 `p_o_msg`：L1 写 'miss:L1'、L3 写 'miss:L3'（CE1 骨架）。
const CE1_MSG: ProcSpec = ProcSpec {
    name: "proc_l1_gate_l3",
    params: "p_o_msg OUT VARCHAR2",
    init: "p_o_msg := '0';",
    l1: "p_o_msg := 'miss:L1'",
    l2: "p_o_msg",
    l3: "p_o_msg := 'miss:L3'",
};

/// 不同目标变量对照：L1 写 `p_o_a`、L3 写 `p_o_b`，互不干扰。
const CE1_AB: ProcSpec = ProcSpec {
    name: "proc_l1_a_gate_l3_b",
    params: "p_o_a OUT VARCHAR2, p_o_b OUT VARCHAR2",
    init: "p_o_a := '0'; p_o_b := '0';",
    l1: "p_o_a := 'miss:L1'",
    l2: "p_o_a",
    l3: "p_o_b := 'miss:L3'",
};

/// L1/L3 处理器赋值引用 IN 形参 `p_i_tag`（出口 SQL 携 `$v_p_i_tag` 帧绑定）：
/// 门控注入后按 token 重收集的绑定须保留该形参。
const CE1_TAG: ProcSpec = ProcSpec {
    name: "proc_l1_gate_l3_tag",
    params: "p_i_tag IN VARCHAR2, p_o_msg OUT VARCHAR2",
    init: "p_o_msg := '0';",
    l1: "p_o_msg := p_i_tag || ':miss:L1'",
    l2: "p_o_msg",
    l3: "p_o_msg := p_i_tag || ':miss:L3'",
};

static CE1_MSG_PROC: LazyLock<String> = LazyLock::new(|| proc_l1_gate_l3(CE1_MSG));
static CE1_AB_PROC: LazyLock<String> = LazyLock::new(|| proc_l1_gate_l3(CE1_AB));
static CE1_TAG_PROC: LazyLock<String> = LazyLock::new(|| proc_l1_gate_l3(CE1_TAG));

/// 混合带尾行 dup 重放骨架：L0 bond(dup 处理器读 carryover `p_o_msg`) →
/// L1 miss → gate → L3 miss → INSERT。尾行 dup 重放时读到的 `p_o_msg` 即
/// 段级 `sync_hybrid_segment_frame` 同步给它的值。
const PROC_DUP0_L1_GATE_L3: &str = "\
CREATE OR REPLACE PROCEDURE proc_dup0_l1_gate_l3(p_o_msg OUT VARCHAR2, p_o_seen OUT VARCHAR2) IS \
  v_kind VARCHAR2(16) := 'INIT'; v_miss VARCHAR2(16) := 'M0'; \
  v_gate VARCHAR2(16) := 'G0'; v_m3 VARCHAR2(16) := 'X0'; \
BEGIN \
  p_o_msg := '0'; p_o_seen := 'NONE'; \
  FOR r IN SELECT seq, security_id, tag FROM cur_rows ORDER BY seq LOOP \
    BEGIN \
      SELECT bond_kind INTO v_kind FROM bond_para WHERE security_id = r.security_id; \
    EXCEPTION WHEN no_data_found THEN p_o_seen := 'no0'; \
      WHEN too_many_rows THEN p_o_seen := p_o_msg || '|dup0:' || r.security_id; END; \
    BEGIN \
      SELECT miss_kind INTO v_miss FROM miss_para WHERE security_id = r.security_id; \
    EXCEPTION WHEN no_data_found THEN p_o_msg := 'miss:L1'; END; \
    BEGIN \
      SELECT gate_kind INTO v_gate FROM gate_para WHERE security_id = r.security_id; \
    EXCEPTION WHEN OTHERS THEN CONTINUE; END; \
    BEGIN \
      SELECT m3_kind INTO v_m3 FROM miss3_para WHERE security_id = r.security_id; \
    EXCEPTION WHEN no_data_found THEN p_o_msg := 'miss:L3'; END; \
    INSERT INTO dst_rows(seq, security_id, kind, tag) \
      VALUES (r.seq, r.security_id, v_kind, v_gate); \
  END LOOP; END;";

#[test]
fn should_keep_gated_out_row_miss_out_in_plain_so() {
    // CE1c（非 hybrid 普通 SO 路径）：行 2 过门控同时触发 L1/L3，行 3 被门控
    // 跳过仅触发 L1——更大 rn 的 'miss:L1' 须胜出。全行批写与 batch_commit
    // 纯非 hybrid 两条路径逐值对账。
    let seeds = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')"],
        gate: vec!["('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        cur: vec!["(2,'S1','b')", "(3,'S2','c')"],
    };
    let (off, on, on_commit) = off_on_both(&seeds, &CE1_MSG_PROC, CE1_MSG.name, 1);
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_plain_matches_off(
        &off,
        &on,
        &on_commit,
        vec![row(2, "S1", "K1", "G1")],
        &[("p_o_msg", "miss:L1")],
    );
}

#[test]
fn should_keep_gated_out_row_miss_out_in_duplicate_hybrid() {
    // CE1（duplicate hybrid 路径）：首行 SD dup 单行重放，其后段 [S1, S2] 同上。
    let seeds = Seeds {
        bond: vec!["('SD','D1')", "('SD','D2')", "('S1','K1')", "('S2','K2')"],
        gate: vec!["('SD','GD')", "('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        cur: vec!["(1,'SD','a')", "(2,'S1','b')", "(3,'S2','c')"],
    };
    let (off, on) = off_on(&seeds, &CE1_MSG_PROC, CE1_MSG.name, 1);
    assert_entered_duplicate_hybrid(&on.fx, 1, 1);
    assert_eq!(
        off.rows,
        vec![row(1, "SD", "INIT", "GD"), row(2, "S1", "K1", "G1")],
        "Off 基线：SD 行 dup 携循环外初值 INIT，S2 行被门控跳过"
    );
    assert_eq!(off.res.outs.get("p_o_msg"), Some(&sv_s("miss:L1")));
    assert_eq!(on.rows, off.rows, "结果行与行序须与 Off 一致");
    assert_eq!(
        on.res.outs, off.res.outs,
        "段级同步须写回 (rn, pc) 最大者 'miss:L1'，而非更早行的 'miss:L3'"
    );
}

#[test]
fn should_let_later_pc_win_on_same_row_in_plain_so() {
    // 同行双 miss_out：无行被门控跳过时，同一 rn 下后 pc 的 'miss:L3' 胜出。
    let seeds = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')"],
        gate: vec!["('S1','G1')", "('S2','G2')"],
        miss: vec![],
        miss3: vec![],
        cur: vec!["(2,'S1','b')", "(3,'S2','c')"],
    };
    let (off, on, on_commit) = off_on_both(&seeds, &CE1_MSG_PROC, CE1_MSG.name, 1);
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_plain_matches_off(
        &off,
        &on,
        &on_commit,
        vec![row(2, "S1", "K1", "G1"), row(3, "S2", "K2", "G2")],
        &[("p_o_msg", "miss:L3")],
    );
}

#[test]
fn should_let_later_pc_win_on_same_row_in_duplicate_hybrid() {
    let seeds = Seeds {
        bond: vec!["('SD','D1')", "('SD','D2')", "('S1','K1')", "('S2','K2')"],
        gate: vec!["('SD','GD')", "('S1','G1')", "('S2','G2')"],
        miss: vec![],
        miss3: vec![],
        cur: vec!["(1,'SD','a')", "(2,'S1','b')", "(3,'S2','c')"],
    };
    let (off, on) = off_on(&seeds, &CE1_MSG_PROC, CE1_MSG.name, 1);
    assert_entered_duplicate_hybrid(&on.fx, 1, 1);
    assert_eq!(
        off.rows,
        vec![
            row(1, "SD", "INIT", "GD"),
            row(2, "S1", "K1", "G1"),
            row(3, "S2", "K2", "G2"),
        ]
    );
    assert_eq!(off.res.outs.get("p_o_msg"), Some(&sv_s("miss:L3")));
    assert_eq!(on.rows, off.rows, "结果行与行序须与 Off 一致");
    assert_eq!(
        on.res.outs, off.res.outs,
        "同行内 pc 靠后的 'miss:L3' 须胜出"
    );
}

#[test]
fn should_let_larger_rn_win_across_gate_in_plain_so() {
    // 反向行序：行 2 被门控跳过仅触发 L1，行 3 过门控同时触发 L1 和 L3——
    // 更大 rn 的 'miss:L3' 胜出。
    let seeds = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')"],
        gate: vec!["('S2','G2')"],
        miss: vec![],
        miss3: vec![],
        cur: vec!["(2,'S1','b')", "(3,'S2','c')"],
    };
    let (off, on, on_commit) = off_on_both(&seeds, &CE1_MSG_PROC, CE1_MSG.name, 1);
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_plain_matches_off(
        &off,
        &on,
        &on_commit,
        vec![row(3, "S2", "K2", "G2")],
        &[("p_o_msg", "miss:L3")],
    );
}

#[test]
fn should_let_larger_rn_win_across_gate_in_duplicate_hybrid() {
    let seeds = Seeds {
        bond: vec!["('SD','D1')", "('SD','D2')", "('S1','K1')", "('S2','K2')"],
        gate: vec!["('SD','GD')", "('S2','G2')"],
        miss: vec![],
        miss3: vec![],
        cur: vec!["(1,'SD','a')", "(2,'S1','b')", "(3,'S2','c')"],
    };
    let (off, on) = off_on(&seeds, &CE1_MSG_PROC, CE1_MSG.name, 1);
    assert_entered_duplicate_hybrid(&on.fx, 1, 1);
    assert_eq!(
        off.rows,
        vec![row(1, "SD", "INIT", "GD"), row(3, "S2", "K2", "G2")]
    );
    assert_eq!(off.res.outs.get("p_o_msg"), Some(&sv_s("miss:L3")));
    assert_eq!(on.rows, off.rows, "结果行与行序须与 Off 一致");
    assert_eq!(on.res.outs, off.res.outs, "更大 rn 的 'miss:L3' 须胜出");
}

#[test]
fn should_keep_distinct_targets_independently_in_plain_so() {
    // 不同目标变量：L1 写 p_o_a、L3 写 p_o_b——互不干扰，各自保留最后触发值。
    let seeds = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')"],
        gate: vec!["('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        cur: vec!["(2,'S1','b')", "(3,'S2','c')"],
    };
    let (off, on, on_commit) = off_on_both(&seeds, &CE1_AB_PROC, CE1_AB.name, 2);
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_plain_matches_off(
        &off,
        &on,
        &on_commit,
        vec![row(2, "S1", "K1", "G1")],
        &[("p_o_a", "miss:L1"), ("p_o_b", "miss:L3")],
    );
}

#[test]
fn should_keep_distinct_targets_independently_in_duplicate_hybrid() {
    let seeds = Seeds {
        bond: vec!["('SD','D1')", "('SD','D2')", "('S1','K1')", "('S2','K2')"],
        gate: vec!["('SD','GD')", "('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        cur: vec!["(1,'SD','a')", "(2,'S1','b')", "(3,'S2','c')"],
    };
    let (off, on) = off_on(&seeds, &CE1_AB_PROC, CE1_AB.name, 2);
    assert_entered_duplicate_hybrid(&on.fx, 1, 1);
    assert_eq!(
        off.rows,
        vec![row(1, "SD", "INIT", "GD"), row(2, "S1", "K1", "G1")]
    );
    assert_eq!(off.res.outs.get("p_o_a"), Some(&sv_s("miss:L1")));
    assert_eq!(off.res.outs.get("p_o_b"), Some(&sv_s("miss:L3")));
    assert_eq!(on.rows, off.rows, "结果行与行序须与 Off 一致");
    assert_eq!(on.res.outs, off.res.outs, "不同目标须各自保留最后触发值");
}

#[test]
fn should_sync_resolved_miss_out_to_trailing_duplicate_replay() {
    // 混合带尾行 dup 重放：首行 SD 与尾行 S4 均为 dup（单行重放），中段
    // [S1, S2] 批写——S2 被门控跳过仅触发 L1，段级同步须写回 'miss:L1'；
    // 尾行 S4 重放时 L0 的 dup 处理器读到的 carryover `p_o_msg` 即该值
    // （v_kind 同理携行 3 的 'K2'）。
    let seeds = Seeds {
        bond: vec![
            "('SD','D1')",
            "('SD','D2')",
            "('S1','K1')",
            "('S2','K2')",
            "('S4','E1')",
            "('S4','E2')",
        ],
        gate: vec!["('SD','GD')", "('S1','G1')", "('S4','G4')"],
        miss: vec![],
        miss3: vec![],
        cur: vec![
            "(1,'SD','a')",
            "(2,'S1','b')",
            "(3,'S2','c')",
            "(4,'S4','d')",
        ],
    };
    let (off, on) = off_on(&seeds, PROC_DUP0_L1_GATE_L3, "proc_dup0_l1_gate_l3", 2);
    assert_entered_duplicate_hybrid(&on.fx, 1, 2);
    assert_eq!(
        off.rows,
        vec![
            row(1, "SD", "INIT", "GD"),
            row(2, "S1", "K1", "G1"),
            row(4, "S4", "K2", "G4"),
        ],
        "Off 基线：S2 被门控跳过不写入；S4 行 v_kind 携行 3 的 'K2'"
    );
    assert_eq!(off.res.outs.get("p_o_msg"), Some(&sv_s("miss:L3")));
    assert_eq!(
        off.res.outs.get("p_o_seen"),
        Some(&sv_s("miss:L1|dup0:S4")),
        "Off：尾行 dup 读到的 carryover 为行 3 触发的 'miss:L1'"
    );
    assert_eq!(on.rows, off.rows, "结果行与行序须与 Off 一致");
    assert_eq!(
        on.res.outs, off.res.outs,
        "段级同步给尾行重放的 p_o_msg 须为 'miss:L1' 而非 'miss:L3'"
    );
}

#[test]
fn should_keep_in_param_bind_in_gated_miss_out_sql() {
    // 出口 SQL 内 `$v_p_i_tag` 帧绑定经门控注入与绑定重收集后仍可解析：
    // 三种形态下胜出值均为 'T:miss:L1'（CE1c 数据，实参 p_i_tag='T'）。
    let seeds = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')"],
        gate: vec!["('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        cur: vec!["(2,'S1','b')", "(3,'S2','c')"],
    };
    let args = [sv_s("T"), SpinValue::Null];
    let name = CE1_TAG.name;
    let mut off = run_mode_args(
        SetOrientedMode::Off,
        &seeds,
        &CE1_TAG_PROC,
        name,
        &args,
        false,
    );
    off.res.outs.remove("p_i_tag");
    assert_eq!(off.res.outs.get("p_o_msg"), Some(&sv_s("T:miss:L1")));
    let mut on = run_mode_args(
        SetOrientedMode::BatchAtomic,
        &seeds,
        &CE1_TAG_PROC,
        name,
        &args,
        false,
    );
    assert_entered_full_range_batch(&on.fx);
    let mut on_commit = run_mode_args(
        SetOrientedMode::BatchAtomic,
        &seeds,
        &CE1_TAG_PROC,
        name,
        &args,
        true,
    );
    assert_entered_pure_non_hybrid(&on_commit.fx);
    for on in [&mut on, &mut on_commit] {
        on.res.outs.remove("p_i_tag");
        assert_eq!(on.rows, off.rows, "结果行与行序须与 Off 一致");
        assert_eq!(on.res.outs, off.res.outs, "OUT 须与 Off 一致");
    }
    // duplicate hybrid 形态：首行 SD dup 单行重放，段 [S1, S2] 同上。
    let hyb_seeds = Seeds {
        bond: vec!["('SD','D1')", "('SD','D2')", "('S1','K1')", "('S2','K2')"],
        gate: vec!["('SD','GD')", "('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        cur: vec!["(1,'SD','a')", "(2,'S1','b')", "(3,'S2','c')"],
    };
    let mut hyb = run_mode_args(
        SetOrientedMode::BatchAtomic,
        &hyb_seeds,
        &CE1_TAG_PROC,
        name,
        &args,
        false,
    );
    assert_entered_duplicate_hybrid(&hyb.fx, 1, 1);
    hyb.res.outs.remove("p_i_tag");
    assert_eq!(hyb.res.outs.get("p_o_msg"), Some(&sv_s("T:miss:L1")));
}
