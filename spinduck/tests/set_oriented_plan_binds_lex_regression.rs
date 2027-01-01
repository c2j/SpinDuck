//! F1 词法对抗回归（PR #78 复审）：verbatim 游标中的美元引号字面量
//! （`$$...$$` / `$tag$...$tag$`）、含 `$` 标识符（`a$v_p_i_gate`）不得
//! 干扰按 SQL 精确过滤 `$v_` 绑定。C1/C2/C3 三形态均在 Off / 全行批写 /
//! `batch_commit=true` 纯非 hybrid / duplicate hybrid 下逐值对账。

#![cfg(feature = "native")]

use spinduck_core::exec::{BindMap, ExecOutcome, RowStream, SqlExecutor};
use spinduck_core::ir::set_oriented::{Report, SetOrientedMode, Status};
use spinduck_core::value::SpinValue;
use spinduck_core::{DuckExecutor, Engine, EngineError, RuleRegistry};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

struct Recorder {
    inner: DuckExecutor,
    queries: Rc<RefCell<Vec<String>>>,
    executes: Rc<RefCell<Vec<String>>>,
}

impl SqlExecutor for Recorder {
    fn query(&self, sql: &str, binds: &BindMap) -> Result<RowStream, EngineError> {
        self.queries.borrow_mut().push(sql.to_string());
        self.inner.query(sql, binds)
    }

    fn execute(&self, sql: &str, binds: &BindMap) -> Result<ExecOutcome, EngineError> {
        self.executes.borrow_mut().push(sql.to_string());
        self.inner.execute(sql, binds)
    }
}

#[derive(Default, Clone)]
struct Seeds {
    bond: Vec<&'static str>,
    gate: Vec<&'static str>,
    gate2: Vec<&'static str>,
    cur: Vec<&'static str>,
}

fn plain_seeds() -> Seeds {
    Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')", "('S3','K3')"],
        gate: vec!["('S1','G1')", "('S2','G2')", "('S3','G3')"],
        gate2: vec!["('S1','H1','g')", "('S2','H2','x')", "('S3','H3','g')"],
        cur: vec![
            "(1,'S1','in','A1')",
            "(2,'S2','in','A2')",
            "(3,'S3','out','A3')",
        ],
    }
}

fn dup_seeds() -> Seeds {
    let mut s = plain_seeds();
    s.bond.extend(["('SD','D1')", "('SD','D2')"]);
    s.gate.push("('SD','GD')");
    s.gate2.push("('SD','HD','g')");
    s.cur.insert(0, "(0,'SD','in','AD')");
    s
}

fn ddl(seeds: &Seeds) -> Vec<String> {
    let mut stmts = vec![
        "CREATE TABLE sys_dummy AS SELECT 1 AS x".to_string(),
        "CREATE TABLE cur_rows(seq INTEGER, security_id VARCHAR, tag VARCHAR, \
         a$v_p_i_gate VARCHAR)"
            .to_string(),
        "CREATE TABLE bond_para(security_id VARCHAR, bond_kind VARCHAR)".to_string(),
        "CREATE TABLE gate_para(security_id VARCHAR, gate_kind VARCHAR)".to_string(),
        "CREATE TABLE miss_para(security_id VARCHAR, miss_kind VARCHAR)".to_string(),
        "CREATE TABLE miss3_para(security_id VARCHAR, m3_kind VARCHAR)".to_string(),
        "CREATE TABLE gate2_para(security_id VARCHAR, gate2_kind VARCHAR, gate2_flag VARCHAR)"
            .to_string(),
        "CREATE TABLE dst_rows(seq INTEGER, security_id VARCHAR, kind VARCHAR, tag VARCHAR)"
            .to_string(),
    ];
    for (table, rows) in [
        ("bond_para", &seeds.bond),
        ("gate_para", &seeds.gate),
        ("gate2_para", &seeds.gate2),
        ("cur_rows", &seeds.cur),
    ] {
        if !rows.is_empty() {
            stmts.push(format!("INSERT INTO {table} VALUES {}", rows.join(",")));
        }
    }
    stmts
}

struct RunOut {
    rows: Vec<Vec<SpinValue>>,
    outs: BTreeMap<String, SpinValue>,
    reports: Vec<Report>,
    queries: Vec<String>,
    executes: Vec<String>,
}

fn run(
    mode: SetOrientedMode,
    seeds: &Seeds,
    proc: &str,
    name: &str,
    args: &[SpinValue],
    batch_commit: bool,
) -> RunOut {
    let queries = Rc::new(RefCell::new(Vec::new()));
    let executes = Rc::new(RefCell::new(Vec::new()));
    let rec = Recorder {
        inner: DuckExecutor::open_in_memory().unwrap(),
        queries: queries.clone(),
        executes: executes.clone(),
    };
    let mut eng = Engine::new(Box::new(rec), RuleRegistry::default());
    eng.batch_commit = batch_commit;
    for sql in ddl(seeds) {
        eng.ex.execute(&sql, &BindMap::new()).unwrap();
    }
    eng.register(proc).unwrap();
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
    let reports = eng.set_oriented_reports().to_vec();
    let query_log = queries.borrow().clone();
    let exec_log = executes.borrow().clone();
    RunOut {
        rows,
        outs: res.outs,
        reports,
        queries: query_log,
        executes: exec_log,
    }
}

struct LexSpec {
    name: &'static str,
    params: &'static str,
    select_expr: &'static str,
    cursor_tail: &'static str,
    gate2_cond: &'static str,
    l1: &'static str,
    insert_tag: &'static str,
}

fn proc(s: &LexSpec) -> String {
    format!(
        "CREATE OR REPLACE PROCEDURE {name}({params}) IS \
         v_miss VARCHAR2(16) := 'M0'; v_kind VARCHAR2(16) := 'INIT'; \
         v_gate VARCHAR2(16) := 'G0'; v_gate2 VARCHAR2(16) := 'H0'; \
         v_m3 VARCHAR2(16) := 'X0'; \
         BEGIN p_o_msg := '0'; \
         FOR r IN SELECT {select_expr} FROM cur_rows{cursor_tail} LOOP \
         BEGIN \
         SELECT miss_kind INTO v_miss FROM miss_para WHERE security_id = r.security_id; \
         EXCEPTION WHEN no_data_found THEN {l1}; END; \
         BEGIN \
         SELECT bond_kind INTO v_kind FROM bond_para \
         WHERE security_id = r.security_id; \
         EXCEPTION WHEN no_data_found THEN p_o_msg := 'no2:' || r.security_id; \
         WHEN too_many_rows THEN p_o_msg := 'dup2:' || r.security_id; END; \
         BEGIN \
         SELECT gate_kind INTO v_gate FROM gate_para WHERE security_id = r.security_id; \
         EXCEPTION WHEN OTHERS THEN CONTINUE; END; \
         BEGIN \
         SELECT gate2_kind INTO v_gate2 FROM gate2_para \
         WHERE security_id = r.security_id AND gate2_flag = {gate2_cond}; \
         EXCEPTION WHEN OTHERS THEN CONTINUE; END; \
         BEGIN \
         SELECT m3_kind INTO v_m3 FROM miss3_para WHERE security_id = r.security_id; \
         EXCEPTION WHEN no_data_found THEN p_o_msg := 'miss:L3'; END; \
         INSERT INTO dst_rows(seq, security_id, kind, tag) \
         VALUES (r.seq, r.security_id, v_kind, {insert_tag}); \
         END LOOP; END;",
        name = s.name,
        params = s.params,
        select_expr = s.select_expr,
        cursor_tail = s.cursor_tail,
        gate2_cond = s.gate2_cond,
        l1 = s.l1,
        insert_tag = s.insert_tag,
    )
}

fn sv_s(v: &str) -> SpinValue {
    SpinValue::Str(v.into())
}

fn row(seq: i64, sid: &str, kind: &str, tag: &str) -> Vec<SpinValue> {
    vec![SpinValue::Int(seq), sv_s(sid), sv_s(kind), sv_s(tag)]
}

fn converted_sql(ro: &RunOut) -> String {
    assert_eq!(
        ro.reports.len(),
        1,
        "应恰有一份集合化报告: {:?}",
        ro.reports
    );
    let Status::Converted { sql, .. } = &ro.reports[0].status else {
        panic!("必须进入 Converted，实际: {:?}", ro.reports);
    };
    sql.clone()
}

fn count_execs(ro: &RunOut, pred: impl Fn(&str) -> bool) -> usize {
    ro.executes.iter().filter(|s| pred(s)).count()
}

fn replay_count(ro: &RunOut) -> usize {
    ro.queries
        .iter()
        .filter(|q| {
            let u = q.to_ascii_uppercase();
            u.contains("BOND_PARA") && !u.contains("__CNT") && !u.contains("__SD_HCUR_")
        })
        .count()
}

fn assert_same(off: &RunOut, on: &RunOut, label: &str) {
    assert_eq!(on.rows, off.rows, "{label}: 结果行与行序须与 Off 一致");
    assert_eq!(on.outs, off.outs, "{label}: OUT 须与 Off 一致");
}

fn assert_full_range_batch(on: &RunOut) {
    converted_sql(on);
    assert!(
        count_execs(on, |s| s
            .contains("CREATE OR REPLACE TEMP TABLE __sd_hcur_"))
            > 0,
        "应物化 __sd_hcur_ 临时表: {:?}",
        on.executes
    );
    let inserts = count_execs(on, |s| s.contains("INSERT INTO"));
    assert_eq!(inserts, 1, "应恰有一条全行批写 INSERT: {:?}", on.executes);
    let full_range = count_execs(on, |s| {
        s.contains("INSERT INTO") && s.contains("__sd_hcur_") && s.contains("COALESCE(NULL")
    });
    assert_eq!(full_range, 1, "全行批写须读 __sd_hcur_ 且段谓词无界");
    assert_eq!(replay_count(on), 0, "空异常集不得有单行重放");
}

fn assert_pure_non_hybrid(on: &RunOut) {
    let sql = converted_sql(on);
    assert!(
        !sql.contains("__sd_hcur_") && !sql.contains("__SD_HCUR__"),
        "纯非 hybrid 报告 SQL 不得引用混合物化表: {sql}"
    );
    assert_eq!(count_execs(on, |s| s.contains("__sd_hcur_")), 0);
    let batch = count_execs(on, |s| {
        s.contains("INSERT INTO") && s.contains("WITH sd_cur AS")
    });
    assert_eq!(batch, 1, "应恰有一条集合批写 INSERT");
    assert_eq!(replay_count(on), 0, "纯非 hybrid 不得有单行重放");
}

fn assert_duplicate_hybrid(on: &RunOut, segments: usize, replays: usize) {
    let sql = converted_sql(on);
    assert!(
        sql.contains("__SD_HCUR__"),
        "duplicate hybrid 报告 SQL: {sql}"
    );
    assert!(
        count_execs(on, |s| s
            .contains("CREATE OR REPLACE TEMP TABLE __sd_hcur_"))
            > 0,
        "应物化 __sd_hcur_ 临时表"
    );
    let segs = count_execs(on, |s| {
        s.contains("INSERT INTO") && s.contains("__sd_hcur_")
    });
    assert_eq!(segs, segments, "分段批写 INSERT 次数不符");
    assert_eq!(replay_count(on), replays, "异常行单行重放次数不符");
}

fn assert_lex_case(
    spec: LexSpec,
    args: &[SpinValue],
    plain_rows: &[Vec<SpinValue>],
    dup_rows: &[Vec<SpinValue>],
) {
    let proc = proc(&spec);
    let name = spec.name;
    let (off, on, on_commit) = (
        run(
            SetOrientedMode::Off,
            &plain_seeds(),
            &proc,
            name,
            args,
            false,
        ),
        run(
            SetOrientedMode::BatchAtomic,
            &plain_seeds(),
            &proc,
            name,
            args,
            false,
        ),
        run(
            SetOrientedMode::BatchAtomic,
            &plain_seeds(),
            &proc,
            name,
            args,
            true,
        ),
    );
    assert_eq!(off.rows, plain_rows, "Off 基线（无 dup）结果行");
    assert_eq!(
        off.outs.get("p_o_msg"),
        Some(&sv_s("miss:L1")),
        "Off 基线 OUT"
    );
    assert_full_range_batch(&on);
    assert_same(&off, &on, "全行批写");
    assert_pure_non_hybrid(&on_commit);
    assert_same(&off, &on_commit, "batch_commit 纯非 hybrid");
    let (doff, hyb) = (
        run(SetOrientedMode::Off, &dup_seeds(), &proc, name, args, false),
        run(
            SetOrientedMode::BatchAtomic,
            &dup_seeds(),
            &proc,
            name,
            args,
            false,
        ),
    );
    assert_eq!(doff.rows, dup_rows, "Off 基线（dup）结果行");
    assert_duplicate_hybrid(&hyb, 1, 1);
    assert_same(&doff, &hyb, "duplicate hybrid");
}

fn plain_expected() -> Vec<Vec<SpinValue>> {
    vec![row(1, "S1", "K1", "G1")]
}

fn dup_expected() -> Vec<Vec<SpinValue>> {
    vec![row(0, "SD", "INIT", "GD"), row(1, "S1", "K1", "G1")]
}

#[test]
fn should_bind_cursor_where_param_with_dollar_quoted_apostrophe() {
    assert_lex_case(
        LexSpec {
            name: "proc_lex_dollar_plain",
            params: "p_i_filter IN VARCHAR2, p_o_msg OUT VARCHAR2",
            select_expr: "seq, security_id, $$ don't $$ AS tag",
            cursor_tail: " WHERE tag = p_i_filter ORDER BY seq",
            gate2_cond: "'g'",
            l1: "p_o_msg := 'miss:L1'",
            insert_tag: "v_gate",
        },
        &[sv_s("in"), SpinValue::Null],
        &plain_expected(),
        &dup_expected(),
    );
}

#[test]
fn should_bind_cursor_where_param_with_tagged_dollar_quoted_apostrophe() {
    assert_lex_case(
        LexSpec {
            name: "proc_lex_dollar_tag_q",
            params: "p_i_filter IN VARCHAR2, p_o_msg OUT VARCHAR2",
            select_expr: "seq, security_id, $q$ don't $q$ AS tag",
            cursor_tail: " WHERE tag = p_i_filter ORDER BY seq",
            gate2_cond: "'g'",
            l1: "p_o_msg := 'miss:L1'",
            insert_tag: "v_gate",
        },
        &[sv_s("in"), SpinValue::Null],
        &plain_expected(),
        &dup_expected(),
    );
}

#[test]
fn should_not_bind_placeholder_text_inside_dollar_quoted_string() {
    assert_lex_case(
        LexSpec {
            name: "proc_lex_dollar_gate",
            params: "p_i_filter IN VARCHAR2, p_i_gate IN VARCHAR2, p_o_msg OUT VARCHAR2",
            select_expr: "seq, security_id, $$ $v_p_i_gate $$ AS tag",
            cursor_tail: " WHERE tag = p_i_filter ORDER BY seq",
            gate2_cond: "p_i_gate",
            l1: "p_o_msg := 'miss:L1'",
            insert_tag: "v_gate",
        },
        &[sv_s("in"), sv_s("g"), SpinValue::Null],
        &plain_expected(),
        &dup_expected(),
    );
}

#[test]
fn should_not_bind_placeholder_text_inside_tagged_dollar_quoted_string() {
    assert_lex_case(
        LexSpec {
            name: "proc_lex_dollar_gate_tagged",
            params: "p_i_filter IN VARCHAR2, p_i_gate IN VARCHAR2, p_o_msg OUT VARCHAR2",
            select_expr: "seq, security_id, $v_p_i_gate$hello$v_p_i_gate$ AS tag",
            cursor_tail: " WHERE tag = p_i_filter ORDER BY seq",
            gate2_cond: "p_i_gate",
            l1: "p_o_msg := 'miss:L1'",
            insert_tag: "v_gate",
        },
        &[sv_s("in"), sv_s("g"), SpinValue::Null],
        &plain_expected(),
        &dup_expected(),
    );
}

#[test]
fn should_not_bind_placeholder_suffix_of_dollar_identifier() {
    assert_lex_case(
        LexSpec {
            name: "proc_lex_ident_dollar",
            params: "p_i_filter IN VARCHAR2, p_i_gate IN VARCHAR2, p_o_msg OUT VARCHAR2",
            select_expr: "seq, security_id, a$v_p_i_gate AS tag",
            cursor_tail: " WHERE tag = p_i_filter ORDER BY seq",
            gate2_cond: "p_i_gate",
            l1: "p_o_msg := 'miss:L1'",
            insert_tag: "v_gate",
        },
        &[sv_s("in"), sv_s("g"), SpinValue::Null],
        &plain_expected(),
        &dup_expected(),
    );
}
