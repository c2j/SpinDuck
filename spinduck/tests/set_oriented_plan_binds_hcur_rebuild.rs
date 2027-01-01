//! `ensure_hcur` 段前重建路径的绑定回归（PR #78 复审 nit-2）：异常行单行
//! 重放之后、末段批写之前，`__sd_hcur_N` 若已缺失则由 `ensure_hcur` 以
//! `<hcur_sql> LIMIT 0` 重建，绑定经 `hcur_bind_map` =
//! `used_binds(hcur_sql, plan.binds)`。三参组合下 `hcur_sql` 只引用游标
//! WHERE 占位符，门控 / INSERT 独占的 `$v_` 不得随 CTAS 下发（整份直传即
//! `KERNEL-0010`）。
//!
//! 拦截型 `SqlExecutor` 在首次异常行重放时 `DROP` 已物化的 `__sd_hcur_*`，
//! 模拟重放的原生调用回滚会话临时表。`set_oriented_plan_binds_regression.rs`
//! 的 `should_bind_each_param_only_to_referencing_sql_in_combination` 只覆盖
//! 入口物化（`materialize_hcur`），本文件补齐重建路径（`ensure_hcur`）。
//! 自包含（不 `#[path]` 引入共享夹具）：只用夹具的一个子集会让其余 `pub`
//! 项成为死代码。

#![cfg(feature = "native")]

use spinduck_core::exec::{BindMap, ExecOutcome, RowStream, SqlExecutor};
use spinduck_core::ir::set_oriented::{Report, SetOrientedMode, Status};
use spinduck_core::value::SpinValue;
use spinduck_core::{DuckExecutor, Engine, EngineError, RuleRegistry};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

/// 三参组合过程（与 `set_oriented_plan_binds_regression.rs::three_params_spec`
/// 同构）：`p_i_filter` 仅在游标 WHERE（`hcur_sql` 独占）、`p_i_gate` 仅在
/// gate2 跳行门控、`p_i_tag` 在 INSERT 与 L1 miss_out。
const PROC: &str = "CREATE OR REPLACE PROCEDURE proc_three_params(\
 p_i_filter IN VARCHAR2, p_i_gate IN VARCHAR2, p_i_tag IN VARCHAR2, p_o_msg OUT VARCHAR2) IS \
 v_miss VARCHAR2(16) := 'M0'; v_kind VARCHAR2(16) := 'INIT'; v_gate VARCHAR2(16) := 'G0'; \
 v_gate2 VARCHAR2(16) := 'H0'; v_m3 VARCHAR2(16) := 'X0'; \
 BEGIN p_o_msg := '0'; \
 FOR r IN SELECT seq, security_id, tag FROM cur_rows WHERE tag = p_i_filter ORDER BY seq LOOP \
 BEGIN SELECT miss_kind INTO v_miss FROM miss_para WHERE security_id = r.security_id; \
 EXCEPTION WHEN no_data_found THEN p_o_msg := 'L:' || p_i_tag; END; \
 BEGIN SELECT bond_kind INTO v_kind FROM bond_para WHERE security_id = r.security_id; \
 EXCEPTION WHEN no_data_found THEN p_o_msg := 'no2:' || r.security_id; \
 WHEN too_many_rows THEN p_o_msg := 'dup2:' || r.security_id; END; \
 BEGIN SELECT gate_kind INTO v_gate FROM gate_para WHERE security_id = r.security_id; \
 EXCEPTION WHEN OTHERS THEN CONTINUE; END; \
 BEGIN SELECT gate2_kind INTO v_gate2 FROM gate2_para \
 WHERE security_id = r.security_id AND gate2_flag = p_i_gate; \
 EXCEPTION WHEN OTHERS THEN CONTINUE; END; \
 BEGIN SELECT m3_kind INTO v_m3 FROM miss3_para WHERE security_id = r.security_id; \
 EXCEPTION WHEN no_data_found THEN p_o_msg := 'miss:L3'; END; \
 INSERT INTO dst_rows(seq, security_id, kind, tag) \
 VALUES (r.seq, r.security_id, v_kind, p_i_tag); \
 END LOOP; END;";

const NAME: &str = "proc_three_params";

/// `__sd_hcur_N` 物化 CTAS 前缀（入口物化与重建同一前缀，重建尾追
/// ` LIMIT 0`）。
const HCUR_CREATE: &str = "CREATE OR REPLACE TEMP TABLE __sd_hcur_";

/// 含 dup 首行 SD 的种子：SD 的 `bond_para` 两行 → `too_many_rows` 异常行
/// （单行重放时 `v_kind` 携循环外初值 `INIT`）；S2 被 gate2 门控跳行；
/// `miss` / `miss3` 留空（L1 / L3 全 miss）。
fn dup_seeds() -> Vec<String> {
    vec![
        "CREATE TABLE sys_dummy AS SELECT 1 AS x",
        "CREATE TABLE cur_rows(seq INTEGER, security_id VARCHAR, tag VARCHAR)",
        "CREATE TABLE bond_para(security_id VARCHAR, bond_kind VARCHAR)",
        "CREATE TABLE gate_para(security_id VARCHAR, gate_kind VARCHAR)",
        "CREATE TABLE miss_para(security_id VARCHAR, miss_kind VARCHAR)",
        "CREATE TABLE miss3_para(security_id VARCHAR, m3_kind VARCHAR)",
        "CREATE TABLE gate2_para(security_id VARCHAR, gate2_kind VARCHAR, gate2_flag VARCHAR)",
        "CREATE TABLE dst_rows(seq INTEGER, security_id VARCHAR, kind VARCHAR, tag VARCHAR)",
        "INSERT INTO bond_para VALUES ('S1','K1'),('S2','K2'),('S3','K3'),('SD','D1'),('SD','D2')",
        "INSERT INTO gate_para VALUES ('S1','G1'),('S2','G2'),('S3','G3'),('SD','GD')",
        "INSERT INTO gate2_para VALUES ('S1','H1','g'),('S2','H2','x'),('S3','H3','g'),('SD','HD','g')",
        "INSERT INTO cur_rows VALUES (0,'SD','in'),(1,'S1','in'),(2,'S2','in'),(3,'S3','out')",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// 拦截型执行器：录制下发 SQL，并记住已物化的 `__sd_hcur_*` 表名；首次
/// 异常行单行重放（不含 `__cnt` / `__sd_hcur_` 的 `bond_para` 逐行查找）
/// 时 `DROP` 该表。`Off` 形态无物化表，`DROP` 分支不可达，可共用。
struct HcurDropper {
    inner: DuckExecutor,
    queries: Rc<RefCell<Vec<String>>>,
    executes: Rc<RefCell<Vec<String>>>,
    hcur: RefCell<Option<String>>,
}

impl SqlExecutor for HcurDropper {
    fn query(&self, sql: &str, binds: &BindMap) -> Result<RowStream, EngineError> {
        self.queries.borrow_mut().push(sql.to_string());
        let u = sql.to_ascii_uppercase();
        let replay = u.contains("BOND_PARA") && !u.contains("__CNT") && !u.contains("__SD_HCUR_");
        if replay {
            if let Some(name) = self.hcur.borrow_mut().take() {
                self.inner
                    .execute(&format!("DROP TABLE {name}"), &BindMap::new())
                    .unwrap();
            }
        }
        self.inner.query(sql, binds)
    }

    fn execute(&self, sql: &str, binds: &BindMap) -> Result<ExecOutcome, EngineError> {
        if let Some(rest) = sql.strip_prefix(HCUR_CREATE) {
            let end = rest.find(' ').unwrap_or(rest.len());
            *self.hcur.borrow_mut() = Some(format!("__sd_hcur_{}", &rest[..end]));
        }
        self.executes.borrow_mut().push(sql.to_string());
        self.inner.execute(sql, binds)
    }
}

struct RunOut {
    rows: Vec<Vec<SpinValue>>,
    outs: BTreeMap<String, SpinValue>,
    reports: Vec<Report>,
    queries: Vec<String>,
    executes: Vec<String>,
}

/// 以拦截型执行器运行（`batch_commit` 取默认 `false`，混合资格开启）。
fn run(mode: SetOrientedMode, proc: &str, name: &str, args: &[SpinValue]) -> RunOut {
    let (queries, executes) = (
        Rc::new(RefCell::new(Vec::new())),
        Rc::new(RefCell::new(Vec::new())),
    );
    let rec = HcurDropper {
        inner: DuckExecutor::open_in_memory().unwrap(),
        queries: queries.clone(),
        executes: executes.clone(),
        hcur: RefCell::new(None),
    };
    let mut eng = Engine::new(Box::new(rec), RuleRegistry::default());
    for sql in dup_seeds() {
        eng.ex.execute(&sql, &BindMap::new()).unwrap();
    }
    eng.register(proc).unwrap();
    eng.set_oriented = mode;
    queries.borrow_mut().clear();
    executes.borrow_mut().clear();
    let outs = eng.call(name, args).unwrap().outs;
    let reports = eng.set_oriented_reports().to_vec();
    let rows = eng
        .ex
        .query(
            "SELECT seq, security_id, kind, tag FROM dst_rows ORDER BY rowid",
            &BindMap::new(),
        )
        .unwrap()
        .fetch_many(1024);
    let (queries, executes) = (queries.borrow().clone(), executes.borrow().clone());
    RunOut {
        rows,
        outs,
        reports,
        queries,
        executes,
    }
}

fn sv_s(v: &str) -> SpinValue {
    SpinValue::Str(v.into())
}

fn row(seq: i64, sid: &str, kind: &str, tag: &str) -> Vec<SpinValue> {
    vec![SpinValue::Int(seq), sv_s(sid), sv_s(kind), sv_s(tag)]
}

fn converted_sql(out: &RunOut) -> String {
    assert_eq!(
        out.reports.len(),
        1,
        "应恰有一份集合化报告: {:?}",
        out.reports
    );
    let Status::Converted { sql, .. } = &out.reports[0].status else {
        panic!("必须进入 Converted，实际: {:?}", out.reports);
    };
    sql.clone()
}

fn count_execs(out: &RunOut, pred: impl Fn(&str) -> bool) -> usize {
    out.executes.iter().filter(|s| pred(s)).count()
}

/// 异常行单行重放次数（不含 `__cnt` / `__sd_hcur_` 的 `bond_para` 逐行查找）。
fn replay_count(out: &RunOut) -> usize {
    out.queries
        .iter()
        .filter(|q| {
            let u = q.to_ascii_uppercase();
            u.contains("BOND_PARA") && !u.contains("__CNT") && !u.contains("__SD_HCUR_")
        })
        .count()
}

#[test]
fn should_rebuild_hcur_with_only_cursor_binds_before_segment_write() {
    // 三参组合 + dup 首行 SD（`too_many_rows` 异常行）。重放 SD 时拦截器
    // DROP `__sd_hcur_N` → 末段批写前 `ensure_hcur` 探活失败 → 以
    // `<hcur_sql> LIMIT 0` 重建：绑定须由 `hcur_bind_map` 过滤为仅游标 WHERE
    // 占位符 `$v_p_i_filter`（门控 `$v_p_i_gate` / INSERT `$v_p_i_tag` 随
    // CTAS 直传即 KERNEL-0010）→ 回灌冻结行 → 位置校验 → 段批写。重建后
    // 仍为 Converted（入口物化 1 次、重建 1 次、1 段批写 + 1 次重放），
    // 结果与 Off 基线逐值一致。
    let args = [sv_s("in"), sv_s("g"), sv_s("T"), SpinValue::Null];
    let off = run(SetOrientedMode::Off, PROC, NAME, &args);
    let want_rows = vec![row(0, "SD", "INIT", "T"), row(1, "S1", "K1", "T")];
    assert_eq!(off.rows, want_rows, "Off 基线结果行");
    assert_eq!(off.outs.get("p_o_msg"), Some(&sv_s("L:T")), "Off 基线 OUT");

    let on = run(SetOrientedMode::BatchAtomic, PROC, NAME, &args);
    // 段批写 INSERT 经 `sd_cur` CTE 读物化表；重建回灌是另一条
    // `INSERT INTO __sd_hcur_N VALUES …`，不得计入。
    let is_segment_insert = |s: &str| {
        s.contains("INSERT INTO") && s.contains("WITH sd_cur AS (SELECT * FROM __sd_hcur_")
    };
    assert!(
        converted_sql(&on).contains("__SD_HCUR__"),
        "须为 duplicate hybrid 的占位符版 Converted"
    );
    assert_eq!(replay_count(&on), 1, "异常行单行重放次数: {:?}", on.queries);
    assert_eq!(
        count_execs(&on, is_segment_insert),
        1,
        "段批写 INSERT 次数: {:?}",
        on.executes
    );
    assert_eq!(
        count_execs(&on, |s| s.starts_with(HCUR_CREATE)
            && !s.ends_with(" LIMIT 0")),
        1,
        "入口物化 CTAS 次数: {:?}",
        on.executes
    );
    assert_eq!(
        count_execs(&on, |s| s.starts_with(HCUR_CREATE)
            && s.ends_with(" LIMIT 0")),
        1,
        "ensure_hcur 重建 CTAS 次数: {:?}",
        on.executes
    );
    assert_eq!(
        on.rows, want_rows,
        "ensure_hcur 重建: 结果行与行序须与 Off 一致"
    );
    assert_eq!(on.outs, off.outs, "ensure_hcur 重建: OUT 须与 Off 一致");
}
