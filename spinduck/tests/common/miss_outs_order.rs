//! CE1 同目标双 `miss_outs` 按 `(rn, pc)` 保序回归的共享 fixture：
//! 录制型执行器、维表/游标种子、`Off`/`BatchAtomic` 对账运行器与
//! `Converted` 三形态（空异常集全行批写 / `batch_commit=true` 纯非 hybrid /
//! duplicate hybrid）显式断言。CE1 骨架过程由 `ProcSpec` 装配
//! （`cursor_tail` 控制游标形态：verbatim / 普通 WHERE）。

#![cfg(feature = "native")]

use spinduck_core::catalog::CallResult;
use spinduck_core::exec::{BindMap, ExecOutcome, RowStream, SqlExecutor};
use spinduck_core::ir::set_oriented::{SetOrientedMode, Status};
use spinduck_core::value::SpinValue;
use spinduck_core::{DuckExecutor, Engine, EngineError, RuleRegistry};
use std::cell::RefCell;
use std::rc::Rc;

pub struct SqlRecorder {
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

pub struct Fixture {
    pub eng: Engine,
    pub queries: Rc<RefCell<Vec<String>>>,
    pub executes: Rc<RefCell<Vec<String>>>,
}

pub struct RunOutput {
    pub fx: Fixture,
    pub res: CallResult,
    pub rows: Vec<Vec<SpinValue>>,
}

/// 维表与游标源种子（每测新建，不共享可变 fixture）。
#[derive(Default)]
pub struct Seeds {
    pub bond: Vec<&'static str>,
    pub gate: Vec<&'static str>,
    pub miss: Vec<&'static str>,
    pub miss3: Vec<&'static str>,
    pub cur: Vec<&'static str>,
    /// 二级门控表 `gate2_para(security_id, gate2_kind, gate2_flag)` 行集。
    pub gate2: Vec<&'static str>,
}

pub fn insert_rows(table: &str, rows: &[&'static str], stmts: &mut Vec<String>) {
    if !rows.is_empty() {
        stmts.push(format!("INSERT INTO {table} VALUES {}", rows.join(",")));
    }
}

pub fn ddl(seeds: &Seeds) -> Vec<String> {
    let mut stmts = vec![
        "CREATE TABLE sys_dummy AS SELECT 1 AS x".to_string(),
        "CREATE TABLE cur_rows(seq INTEGER, security_id VARCHAR, tag VARCHAR)".to_string(),
        "CREATE TABLE bond_para(security_id VARCHAR, bond_kind VARCHAR)".to_string(),
        "CREATE TABLE gate_para(security_id VARCHAR, gate_kind VARCHAR)".to_string(),
        "CREATE TABLE miss_para(security_id VARCHAR, miss_kind VARCHAR)".to_string(),
        "CREATE TABLE miss3_para(security_id VARCHAR, m3_kind VARCHAR)".to_string(),
        "CREATE TABLE gate2_para(security_id VARCHAR, gate2_kind VARCHAR, gate2_flag VARCHAR)"
            .to_string(),
        "CREATE TABLE dst_rows(seq INTEGER, security_id VARCHAR, kind VARCHAR, tag VARCHAR)"
            .to_string(),
    ];
    insert_rows("bond_para", &seeds.bond, &mut stmts);
    insert_rows("gate_para", &seeds.gate, &mut stmts);
    insert_rows("miss_para", &seeds.miss, &mut stmts);
    insert_rows("miss3_para", &seeds.miss3, &mut stmts);
    insert_rows("gate2_para", &seeds.gate2, &mut stmts);
    insert_rows("cur_rows", &seeds.cur, &mut stmts);
    stmts
}

pub fn run_mode(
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

pub fn run_mode_args(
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
pub fn off_on_both(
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
pub fn off_on(seeds: &Seeds, proc: &str, name: &str, arity: usize) -> (RunOutput, RunOutput) {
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

pub fn sv_s(v: &str) -> SpinValue {
    SpinValue::Str(v.into())
}

pub fn row(seq: i64, sid: &str, kind: &str, tag: &str) -> Vec<SpinValue> {
    vec![SpinValue::Int(seq), sv_s(sid), sv_s(kind), sv_s(tag)]
}

pub fn converted_sql(fx: &Fixture) -> String {
    let reports = fx.eng.set_oriented_reports();
    assert_eq!(reports.len(), 1, "应恰有一份集合化报告: {reports:?}");
    let Status::Converted { sql, .. } = &reports[0].status else {
        panic!("必须进入 Converted，实际: {reports:?}");
    };
    sql.clone()
}

/// 异常行单行重放次数（不含 `__cnt`/`__sd_hcur_` 的 `bond_para` 逐行查找）。
pub fn replay_count(fx: &Fixture) -> usize {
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
pub fn count_execs(fx: &Fixture, pred: impl Fn(&str) -> bool) -> usize {
    fx.executes.borrow().iter().filter(|s| pred(s)).count()
}

pub fn has_hcur_create(fx: &Fixture) -> bool {
    count_execs(fx, |s| {
        s.contains("CREATE OR REPLACE TEMP TABLE __sd_hcur_")
    }) > 0
}

/// 断言真实进入"空异常集 → 全行批写"路径（混合资格开启但无 dup 行）：
/// 恰一条引用 `__sd_hcur_` 的全范围批写 INSERT（`COALESCE(NULL` 段谓词），
/// 零次单行重放；miss_out 走非 hybrid 的 `miss_out.sql` 逐条回填。
pub fn assert_entered_full_range_batch(fx: &Fixture) {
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
pub fn assert_entered_pure_non_hybrid(fx: &Fixture) {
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
pub fn assert_entered_duplicate_hybrid(fx: &Fixture, segments: usize, replays: usize) {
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
pub fn assert_plain_matches_off(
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
pub struct ProcSpec {
    pub name: &'static str,
    pub params: &'static str,
    /// 循环前 OUT 初值语句。
    pub init: &'static str,
    /// L1（门控前）no_data_found 处理器赋值语句。
    pub l1: &'static str,
    /// L2 处理器赋值目标变量（`no2:`/`dup2:` 前缀）。
    pub l2: &'static str,
    /// L3（门控后）no_data_found 处理器赋值语句。
    pub l3: &'static str,
    /// 游标 `FROM cur_rows` 之后的尾部子句：`" ORDER BY seq"` = 全表 verbatim
    /// 游标；`" WHERE … ORDER BY …"` = verbatim 带过滤；`" WHERE …"`（无
    /// ORDER BY）= 普通非 verbatim 游标。
    pub cursor_tail: &'static str,
    /// INSERT `tag` 列表达式（默认 `v_gate`；可引用 IN 形参）。
    pub insert_tag: &'static str,
}

/// L1 miss → L2 bond(dup handler) → gate(filter_on_miss) → L3 miss → INSERT：
/// `INSERT` 写 `v_kind`（L2 命中值/carryover）与 `insert_tag`（门控命中值
/// `v_gate`，可拼接 IN 形参）。
pub fn proc_l1_gate_l3(s: ProcSpec) -> String {
    format!(
        "CREATE OR REPLACE PROCEDURE {name}({params}) IS \
         v_miss VARCHAR2(16) := 'M0'; v_kind VARCHAR2(16) := 'INIT'; \
         v_gate VARCHAR2(16) := 'G0'; v_m3 VARCHAR2(16) := 'X0'; \
         BEGIN {init} \
         FOR r IN SELECT seq, security_id, tag FROM cur_rows{cursor_tail} LOOP \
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
           VALUES (r.seq, r.security_id, v_kind, {insert_tag}); \
         END LOOP; END;",
        name = s.name,
        params = s.params,
        init = s.init,
        l1 = s.l1,
        l2 = s.l2,
        l3 = s.l3,
        cursor_tail = s.cursor_tail,
        insert_tag = s.insert_tag,
    )
}
