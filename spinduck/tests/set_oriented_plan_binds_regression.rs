//! 按 SQL 精准过滤 `$v_` 绑定回归（PR #75 复审第 6 条「既有旁路债务」）：
//! `duckdb-rs` 同时拒绝缺失与多余命名参数，而 `plan.binds` 是批写/物化/守卫/
//! 出口各条 SQL 占位符的并集——混合计划的 `sd_cur` 在计划期即改读
//! `__SD_HCUR__`，`plan.sql`/`seg_sql` 不含游标 WHERE 占位符；`hcur_sql`
//! 只含游标行集的占位符。改前四处把整份 `plan.binds` 直传：
//! - `exec_region_sql` / `exec_hybrid_segment`（形参仅出现在游标 WHERE）→
//!   `KERNEL-0010: Invalid parameter name`；
//! - `materialize_hcur` / `ensure_hcur` CTAS（形参仅出现在门控谓词 / INSERT /
//!   查找过滤）→ CTAS 多余参数失败后 `HybridHcurMaterializeFailed` 静默
//!   串行回退（`Converted` 降级）。
//!
//! 每个场景逐值对账 `SetOriented::BatchAtomic` vs `SetOriented::Off` 的
//! 结果行、行序与 OUT 参数，并显式断言真正进入 `Converted` 的三种形态：
//! 空异常集全行批写（`batch_commit=false`）/ `batch_commit=true` 纯非
//! hybrid / duplicate hybrid。共享 fixture 见 `common/miss_outs_order.rs`。

#![cfg(feature = "native")]

#[path = "common/miss_outs_order.rs"]
mod miss_outs_order;

use miss_outs_order::{
    assert_entered_duplicate_hybrid, assert_entered_full_range_batch,
    assert_entered_pure_non_hybrid, assert_plain_matches_off, off_on, off_on_both, proc_l1_gate_l3,
    row, run_mode, run_mode_args, sv_s, ProcSpec, RunOutput, Seeds,
};
use spinduck_core::ir::set_oriented::SetOrientedMode;
use spinduck_core::value::SpinValue;
use std::collections::BTreeMap;

/// 骨架规格：L1 miss → L2 bond（dup 处理器，可选静态过滤）→ gate1 →
/// gate2 跳行门控（`gate2_flag = {gate2_cond}`）→ L3 miss → INSERT。
/// 各槽位指定形参出现位置，构造「形参仅出现在某一类 SQL」的场景。
struct Spec {
    name: &'static str,
    /// 形参列表（须含 `p_o_msg OUT VARCHAR2`）。
    params: &'static str,
    /// 游标 `FROM cur_rows` 之后的尾部子句。
    cursor_tail: &'static str,
    /// L2 bond 查找 `WHERE security_id = r.security_id` 之后的追加谓词。
    bond_filter: &'static str,
    /// gate2 门控右值：形参名（门控谓词引用形参）或字面量 `'g'`（不引用）。
    gate2_cond: &'static str,
    /// L1 处理器赋值语句。
    l1: &'static str,
    /// INSERT `tag` 列表达式。
    insert_tag: &'static str,
}

fn proc(s: &Spec) -> String {
    format!(
        "CREATE OR REPLACE PROCEDURE {name}({params}) IS \
         v_miss VARCHAR2(16) := 'M0'; v_kind VARCHAR2(16) := 'INIT'; \
         v_gate VARCHAR2(16) := 'G0'; v_gate2 VARCHAR2(16) := 'H0'; \
         v_m3 VARCHAR2(16) := 'X0'; \
         BEGIN p_o_msg := '0'; \
         FOR r IN SELECT seq, security_id, tag FROM cur_rows{cursor_tail} LOOP \
         BEGIN \
         SELECT miss_kind INTO v_miss FROM miss_para WHERE security_id = r.security_id; \
         EXCEPTION WHEN no_data_found THEN {l1}; END; \
         BEGIN \
         SELECT bond_kind INTO v_kind FROM bond_para \
         WHERE security_id = r.security_id{bond_filter}; \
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
        cursor_tail = s.cursor_tail,
        bond_filter = s.bond_filter,
        gate2_cond = s.gate2_cond,
        l1 = s.l1,
        insert_tag = s.insert_tag,
    )
}

/// 无 dup 标准种子：S1/S2/S3 维表齐全，`miss`/`miss3` 留空（L1/L3 全
/// miss）；gate2 S1/S3 带 `g`、S2 带 `x`——门控条件为 `g` 时 S2 被跳行
/// （S2 行只触发 L1，`'miss:L1'` 以更大 rn 胜出）。
fn plain_seeds() -> Seeds {
    Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')", "('S3','K3')"],
        gate: vec!["('S1','G1')", "('S2','G2')", "('S3','G3')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec!["('S1','H1','g')", "('S2','H2','x')", "('S3','H3','g')"],
        cur: vec!["(1,'S1','in')", "(2,'S2','in')", "(3,'S3','out')"],
    }
}

/// 标准种子，仅替换 `bond_para` 行集。
fn plain_seeds_with_bond(bond: Vec<&'static str>) -> Seeds {
    let mut s = plain_seeds();
    s.bond = bond;
    s
}

/// 含 dup 标准种子：追加首行 SD（bond 两行 → `too_many_rows` 异常行，
/// 单行重放时 `v_kind` 携循环外初值 `INIT`）。
fn dup_seeds() -> Seeds {
    let mut s = plain_seeds();
    s.bond.extend(["('SD','D1')", "('SD','D2')"]);
    s.gate.push("('SD','GD')");
    s.gate2.push("('SD','HD','g')");
    s.cur.insert(0, "(0,'SD','in')");
    s
}

/// 标准种子、全表游标下过门控行的期望（S2 被 gate2 跳过），`tag` 列为
/// INSERT 常量表达式取值 `tag`。
fn std_rows(tag: &str) -> Vec<Vec<SpinValue>> {
    vec![row(1, "S1", "K1", tag), row(3, "S3", "K3", tag)]
}

/// 标准种子、全表游标下过门控行，`tag` 列为门控命中值 `v_gate`。
fn std_gate_rows() -> Vec<Vec<SpinValue>> {
    vec![row(1, "S1", "K1", "G1"), row(3, "S3", "K3", "G3")]
}

/// 标准种子、游标 `WHERE tag = 'in'` 下过门控行的期望。
fn std_rows_filtered(tag: &str) -> Vec<Vec<SpinValue>> {
    vec![row(1, "S1", "K1", tag)]
}

/// 含 dup 首行 SD 的全表游标过门控行，`tag` 列为 INSERT 常量表达式取值
/// `tag`（S1/S3 的 L2 命中值为 K1/K3）。
fn std_dup_rows(tag: &str) -> Vec<Vec<SpinValue>> {
    vec![
        row(0, "SD", "INIT", tag),
        row(1, "S1", "K1", tag),
        row(3, "S3", "K3", tag),
    ]
}

/// 含 dup 首行 SD、`tag` 列为门控命中值 `v_gate` 的全表游标过门控行；
/// `k1` / `k3` = S1 / S3 行的 L2 命中值。
fn std_dup_gate_rows(k1: &str, k3: &str) -> Vec<Vec<SpinValue>> {
    vec![
        row(0, "SD", "INIT", "GD"),
        row(1, "S1", k1, "G1"),
        row(3, "S3", k3, "G3"),
    ]
}

/// 含 dup 首行 SD、游标 `WHERE tag = 'in'` 下过门控行，`tag` 列为常量 `tag`。
fn std_dup_rows_filtered(tag: &str) -> Vec<Vec<SpinValue>> {
    vec![row(0, "SD", "INIT", tag), row(1, "S1", "K1", tag)]
}

/// 含 dup 首行 SD、游标 `WHERE tag = 'in'` 下过门控行，`tag` 列为门控
/// 命中值 `v_gate`（SD → GD、S1 → G1）。
fn std_dup_rows_filtered_gate() -> Vec<Vec<SpinValue>> {
    vec![row(0, "SD", "INIT", "GD"), row(1, "S1", "K1", "G1")]
}

/// `tag` 列为 NULL 的结果行（INSERT 列实参为 NULL）。
fn null_tag_row(seq: i64, sid: &str, kind: &str) -> Vec<SpinValue> {
    vec![SpinValue::Int(seq), sv_s(sid), sv_s(kind), SpinValue::Null]
}

/// Off 基线期望：种子数据 + 结果行（按插入序）+ 循环后 `p_o_msg`。
struct Expected {
    seeds: Seeds,
    rows: Vec<Vec<SpinValue>>,
    msg: SpinValue,
}

/// 一个场景：例程名、过程文本、实参、IN 形参名（对账前自 `outs` 剔除），
/// 以及无 dup / 含 dup 两份数据下的 Off 基线期望。
struct Case {
    name: &'static str,
    proc: String,
    args: Vec<SpinValue>,
    inputs: Vec<&'static str>,
    plain: Expected,
    hyb: Expected,
}

fn expected(seeds: Seeds, rows: Vec<Vec<SpinValue>>, msg: &str) -> Expected {
    Expected {
        seeds,
        rows,
        msg: sv_s(msg),
    }
}

/// 带实参的三形态：`(off, 全行批写, batch_commit 纯非 hybrid)`。
fn shapes(
    seeds: &Seeds,
    proc: &str,
    name: &str,
    args: &[SpinValue],
) -> (RunOutput, RunOutput, RunOutput) {
    (
        run_mode_args(SetOrientedMode::Off, seeds, proc, name, args, false),
        run_mode_args(SetOrientedMode::BatchAtomic, seeds, proc, name, args, false),
        run_mode_args(SetOrientedMode::BatchAtomic, seeds, proc, name, args, true),
    )
}

/// 带实参的 duplicate hybrid 形态：`(off, on)`。
fn hybrid(seeds: &Seeds, proc: &str, name: &str, args: &[SpinValue]) -> (RunOutput, RunOutput) {
    (
        run_mode_args(SetOrientedMode::Off, seeds, proc, name, args, false),
        run_mode_args(SetOrientedMode::BatchAtomic, seeds, proc, name, args, false),
    )
}

/// `On` 形态与 `Off` 基线逐值对账：结果行（含行序）与剔除 IN 形参后的
/// 全部 OUT。
fn assert_on_matches_off(off: &RunOutput, on: &RunOutput, label: &str, inputs: &[&str]) {
    assert_eq!(on.rows, off.rows, "{label}: 结果行与行序须与 Off 一致");
    let outs = |r: &RunOutput| -> BTreeMap<String, SpinValue> {
        r.res
            .outs
            .iter()
            .filter(|(k, _)| !inputs.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    assert_eq!(outs(on), outs(off), "{label}: OUT 须与 Off 一致");
}

/// Off 基线逐值锁定。
fn assert_off_baseline(off: &RunOutput, want: &Expected, label: &str) {
    assert_eq!(off.rows, want.rows, "Off 基线（{label}）结果行");
    assert_eq!(
        off.res.outs.get("p_o_msg"),
        Some(&want.msg),
        "Off 基线（{label}）OUT"
    );
}

/// 单场景全量对账：Off 基线逐值锁定 → 两条非 hybrid 形态 Converted 且
/// 与 Off 一致 → duplicate hybrid 形态 Converted（1 段批写 + 1 次单行重放）
/// 且与同数据的 Off 一致。
fn assert_case(c: &Case) {
    let (name, proc) = (c.name, c.proc.as_str());
    let (off, on, on_commit) = shapes(&c.plain.seeds, proc, name, &c.args);
    assert_off_baseline(&off, &c.plain, "无 dup");
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_on_matches_off(&off, &on, "全行批写", &c.inputs);
    assert_on_matches_off(&off, &on_commit, "batch_commit 纯非 hybrid", &c.inputs);
    let (hoff, hyb) = hybrid(&c.hyb.seeds, proc, name, &c.args);
    assert_off_baseline(&hoff, &c.hyb, "dup");
    assert_entered_duplicate_hybrid(&hyb.fx, 1, 1);
    assert_on_matches_off(&hoff, &hyb, "duplicate hybrid", &c.inputs);
}

/// 游标 WHERE 独占形参 `p_i_filter`：INSERT 写 `v_gate`，gate2 取字面量
/// `'g'`——该形参只出现在游标行集（`hcur_sql`）而不出现在批写/段 SQL。
fn cursor_where_spec(name: &'static str, cursor_tail: &'static str) -> Spec {
    Spec {
        name,
        params: "p_i_filter IN VARCHAR2, p_o_msg OUT VARCHAR2",
        cursor_tail,
        bond_filter: "",
        gate2_cond: "'g'",
        l1: "p_o_msg := 'miss:L1'",
        insert_tag: "v_gate",
    }
}

fn cursor_where_case(name: &'static str, cursor_tail: &'static str) -> Case {
    Case {
        proc: proc(&cursor_where_spec(name, cursor_tail)),
        name,
        args: vec![sv_s("in"), SpinValue::Null],
        inputs: vec!["p_i_filter"],
        plain: expected(plain_seeds(), vec![row(1, "S1", "K1", "G1")], "miss:L1"),
        hyb: expected(dup_seeds(), std_dup_rows_filtered_gate(), "miss:L1"),
    }
}

#[test]
fn should_bind_cursor_where_param_only_in_cursor_sql_verbatim() {
    // 形参仅在游标 WHERE（verbatim 游标）：改前全行批写与 duplicate hybrid
    // 的批写/段 SQL 读 `__sd_hcur_N` 却携 `$v_p_i_filter` → KERNEL-0010。
    assert_case(&cursor_where_case(
        "proc_cur_where_verbatim",
        " WHERE tag = p_i_filter ORDER BY seq",
    ));
}

#[test]
fn should_bind_cursor_where_param_only_in_cursor_sql_plain() {
    // 同上，普通（非 verbatim）游标 WHERE：`plan.sql` 的非 hcur 形态
    // （batch_commit=true）保留该占位符，hcur 形态不再含。
    assert_case(&cursor_where_case(
        "proc_cur_where_plain",
        " WHERE tag = p_i_filter",
    ));
}

/// 门控谓词独占形参 `p_i_gate`：只出现在 gate2 跳行门控（游标 WHERE /
/// INSERT 均不引用）。
fn gate_spec(name: &'static str) -> Spec {
    Spec {
        name,
        params: "p_i_gate IN VARCHAR2, p_o_msg OUT VARCHAR2",
        cursor_tail: " ORDER BY seq",
        bond_filter: "",
        gate2_cond: "p_i_gate",
        l1: "p_o_msg := 'miss:L1'",
        insert_tag: "v_gate",
    }
}

/// INSERT 独占形参 `p_i_tag`：只出现在 INSERT 列表达式。
fn insert_spec(name: &'static str) -> Spec {
    Spec {
        name,
        params: "p_i_tag IN VARCHAR2, p_o_msg OUT VARCHAR2",
        cursor_tail: " ORDER BY seq",
        bond_filter: "",
        gate2_cond: "'g'",
        l1: "p_o_msg := 'miss:L1'",
        insert_tag: "p_i_tag",
    }
}

#[test]
fn should_keep_converted_when_param_only_in_gate_predicate() {
    // 形参仅在 gate2 跳行门控谓词（游标 WHERE / INSERT 均不引用）：改前
    // `materialize_hcur` CTAS 携全量 plan.binds → 多余参数 → CTAS 失败 →
    // HybridHcurMaterializeFailed 静默串行回退（Skipped，Converted 降级）。
    assert_case(&Case {
        name: "proc_gate_only",
        proc: proc(&gate_spec("proc_gate_only")),
        args: vec![sv_s("g"), SpinValue::Null],
        inputs: vec!["p_i_gate"],
        plain: expected(plain_seeds(), std_gate_rows(), "miss:L3"),
        hyb: expected(dup_seeds(), std_dup_gate_rows("K1", "K3"), "miss:L3"),
    });
}

#[test]
fn should_keep_converted_when_param_only_in_insert() {
    // 形参仅在 INSERT 列表达式：`hcur_sql` 不含该占位符，改前同样落
    // HybridHcurMaterializeFailed 串行回退。
    assert_case(&Case {
        name: "proc_insert_only",
        proc: proc(&insert_spec("proc_insert_only")),
        args: vec![sv_s("T"), SpinValue::Null],
        inputs: vec!["p_i_tag"],
        plain: expected(plain_seeds(), std_rows("T"), "miss:L3"),
        hyb: expected(dup_seeds(), std_dup_rows("T"), "miss:L3"),
    });
}

#[test]
fn should_keep_converted_when_param_only_in_lookup_filter() {
    // 形参仅在 L2 bond 查找的静态过滤 `bond_kind = p_i_kind`（实参 'D'）：
    // S1 另有被滤掉的 'X' 行——过滤不生效时 S1 即为 dup，实参真实参与语义。
    let spec = Spec {
        name: "proc_lookup_only",
        params: "p_i_kind IN VARCHAR2, p_o_msg OUT VARCHAR2",
        cursor_tail: " ORDER BY seq",
        bond_filter: " AND bond_kind = p_i_kind",
        gate2_cond: "'g'",
        l1: "p_o_msg := 'miss:L1'",
        insert_tag: "v_gate",
    };
    let bond = vec!["('S1','D')", "('S1','X')", "('S2','D')", "('S3','D')"];
    let mut hyb_bond = bond.clone();
    hyb_bond.extend(["('SD','D')", "('SD','D')"]);
    let mut hyb_seeds = dup_seeds();
    hyb_seeds.bond = hyb_bond;
    assert_case(&Case {
        name: "proc_lookup_only",
        proc: proc(&spec),
        args: vec![sv_s("D"), SpinValue::Null],
        inputs: vec!["p_i_kind"],
        plain: expected(
            plain_seeds_with_bond(bond),
            vec![row(1, "S1", "D", "G1"), row(3, "S3", "D", "G3")],
            "miss:L3",
        ),
        hyb: expected(hyb_seeds, std_dup_gate_rows("D", "D"), "miss:L3"),
    });
}

/// miss_out 独占形参场景：复用夹具的 CE1 单门控骨架（`proc_l1_gate_l3`），
/// L1 处理器赋值引用 IN 形参 `p_i_tag`——与 PR #75 的 CE1_TAG 过程同构。
fn miss_out_only_proc() -> String {
    proc_l1_gate_l3(ProcSpec {
        name: "proc_l1_gate_l3_tag",
        params: "p_i_tag IN VARCHAR2, p_o_msg OUT VARCHAR2",
        init: "p_o_msg := '0';",
        l1: "p_o_msg := p_i_tag || ':miss:L1'",
        l2: "p_o_msg",
        l3: "p_o_msg := 'miss:L3'",
        cursor_tail: " ORDER BY seq",
        insert_tag: "v_gate",
    })
}

#[test]
fn should_keep_converted_when_param_only_in_miss_out() {
    // 形参仅在 L1 处理器赋值（miss_out 出口）：plan.binds 本就不含它
    // （出口绑定由 PR #75 的 `split_binds` 自 raw.binds 携带），改前即绿，
    // 作为全链路盘点闭环的守护；S3 无 gate1 命中被跳过，最终 OUT 为 S3
    // 行 L1 赋值（实参拼接的 'T:miss:L1'，以更大 rn 胜出）。
    // gate1 去掉 S3 行：S3 无命中被跳过（CONTINUE），只触发 L1。
    let mut plain = plain_seeds();
    plain.gate.pop();
    let mut hyb = dup_seeds();
    hyb.gate.remove(2);
    assert_case(&Case {
        name: "proc_l1_gate_l3_tag",
        proc: miss_out_only_proc(),
        args: vec![sv_s("T"), SpinValue::Null],
        inputs: vec!["p_i_tag"],
        plain: expected(
            plain,
            vec![row(1, "S1", "K1", "G1"), row(2, "S2", "K2", "G2")],
            "T:miss:L1",
        ),
        hyb: expected(
            hyb,
            vec![
                row(0, "SD", "INIT", "GD"),
                row(1, "S1", "K1", "G1"),
                row(2, "S2", "K2", "G2"),
            ],
            "T:miss:L1",
        ),
    });
}

/// 组合场景骨架：三个形参分别仅出现在游标 WHERE（`p_i_filter`）、gate2
/// 门控谓词（`p_i_gate`）与 INSERT + L1 miss_out（`p_i_tag`）。
fn three_params_spec() -> Spec {
    Spec {
        name: "proc_three_params",
        params: "p_i_filter IN VARCHAR2, p_i_gate IN VARCHAR2, p_i_tag IN VARCHAR2, p_o_msg OUT VARCHAR2",
        cursor_tail: " WHERE tag = p_i_filter ORDER BY seq",
        bond_filter: "",
        gate2_cond: "p_i_gate",
        l1: "p_o_msg := 'L:' || p_i_tag",
        insert_tag: "p_i_tag",
    }
}

const THREE_INPUTS: [&str; 3] = ["p_i_filter", "p_i_gate", "p_i_tag"];

#[test]
fn should_bind_each_param_only_to_referencing_sql_in_combination() {
    // plan.binds = {游标 WHERE, 门控, INSERT} 三形参的并集；hcur_sql 只引用
    // `$v_p_i_filter`，批写/段 SQL 只引用 `$v_p_i_gate`/`$v_p_i_tag`。
    assert_case(&Case {
        name: "proc_three_params",
        proc: proc(&three_params_spec()),
        args: vec![sv_s("in"), sv_s("g"), sv_s("T"), SpinValue::Null],
        inputs: THREE_INPUTS.to_vec(),
        plain: expected(plain_seeds(), std_rows_filtered("T"), "L:T"),
        hyb: expected(dup_seeds(), std_dup_rows_filtered("T"), "L:T"),
    });
}

#[test]
fn should_bind_combined_params_when_argument_values_are_null() {
    // NULL 实参：INSERT 列实参为 NULL → 结果行 `tag` 为 NULL（NULL 经绑定
    // 写入批写/段 INSERT）；L1 赋值 `'L:' || NULL` 按 `||` 语义得 `'L:'`。
    assert_case(&Case {
        name: "proc_three_params",
        proc: proc(&three_params_spec()),
        args: vec![sv_s("in"), sv_s("g"), SpinValue::Null, SpinValue::Null],
        inputs: THREE_INPUTS.to_vec(),
        plain: expected(plain_seeds(), vec![null_tag_row(1, "S1", "K1")], "L:"),
        hyb: expected(
            dup_seeds(),
            vec![null_tag_row(0, "SD", "INIT"), null_tag_row(1, "S1", "K1")],
            "L:",
        ),
    });
}

#[test]
fn should_bind_combined_params_when_gate_argument_is_null() {
    // 门控实参 NULL：`gate2_flag = NULL` 恒不成立，全部行被跳行（零批写）；
    // 段级同步须写回末行 L1 赋值 `'L:'`（`p_i_tag` 亦为 NULL）。
    assert_case(&Case {
        name: "proc_three_params",
        proc: proc(&three_params_spec()),
        args: vec![
            sv_s("in"),
            SpinValue::Null,
            SpinValue::Null,
            SpinValue::Null,
        ],
        inputs: THREE_INPUTS.to_vec(),
        plain: expected(plain_seeds(), vec![], "L:"),
        hyb: expected(dup_seeds(), vec![], "L:"),
    });
}

#[test]
fn should_bind_null_arguments_in_full_range_batch_and_pure_non_hybrid() {
    // 全 NULL 实参（夹具 `run_mode` 的 arity 口径）：游标 `tag = NULL` 恒不
    // 成立 → 空游标 → 异常集必空；物化 CTAS / 批写 SQL / 出口 SQL 各自以
    // NULL 绑定求值，批写 0 行、出口无 miss 行，OUT 保持循环前初值 '0'。
    let proc = proc(&three_params_spec());
    let (off, on, on_commit) = off_on_both(&dup_seeds(), &proc, "proc_three_params", 4);
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_plain_matches_off(&off, &on, &on_commit, vec![], &[("p_o_msg", "0")]);
}

#[test]
fn should_bind_on_empty_source_in_full_range_batch_and_pure_non_hybrid() {
    // 源表为空（`cur_rows` 零行，全 NULL 实参）：同样落「空异常集 → 全行
    // 批写」；两条 Converted 形态（全行批写 / `batch_commit` 纯非 hybrid）
    // 的结果行 / OUT 均与 Off 一致（空行、'0'），不含 duplicate hybrid。
    let proc = proc(&three_params_spec());
    let mut seeds = dup_seeds();
    seeds.cur = Vec::new();
    let (off, on) = off_on(&seeds, &proc, "proc_three_params", 4);
    assert_entered_full_range_batch(&on.fx);
    assert_on_matches_off(&off, &on, "全行批写", &THREE_INPUTS);
    let on_commit = run_mode(
        SetOrientedMode::BatchAtomic,
        &seeds,
        &proc,
        "proc_three_params",
        4,
        true,
    );
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_on_matches_off(&off, &on_commit, "batch_commit 纯非 hybrid", &THREE_INPUTS);
    assert!(off.rows.is_empty(), "Off 基线结果行: {:?}", off.rows);
    assert_eq!(off.res.outs.get("p_o_msg"), Some(&sv_s("0")));
}

#[test]
fn should_not_bind_prefix_colliding_param_in_batch_sql() {
    // 前缀碰撞：游标 WHERE 引用 `p_i_f`、门控引用 `p_i_flag`。批写/段 SQL
    // 只含 `$v_p_i_flag`——按子串匹配会把 `$v_p_i_f` 误判为被引用（多余
    // 参数 → KERNEL-0010），须按完整 token 边界判定。
    let spec = Spec {
        name: "proc_prefix_collision",
        params: "p_i_f IN VARCHAR2, p_i_flag IN VARCHAR2, p_o_msg OUT VARCHAR2",
        cursor_tail: " WHERE tag = p_i_f ORDER BY seq",
        bond_filter: "",
        gate2_cond: "p_i_flag",
        l1: "p_o_msg := 'miss:L1'",
        insert_tag: "v_gate",
    };
    assert_case(&Case {
        name: "proc_prefix_collision",
        proc: proc(&spec),
        args: vec![sv_s("in"), sv_s("g"), SpinValue::Null],
        inputs: vec!["p_i_f", "p_i_flag"],
        plain: expected(plain_seeds(), std_rows_filtered("G1"), "miss:L1"),
        hyb: expected(dup_seeds(), std_dup_rows_filtered_gate(), "miss:L1"),
    });
}

#[test]
fn should_not_bind_prefix_colliding_param_in_hcur_sql() {
    // 反向碰撞：游标 WHERE 引用 `p_i_flag`、门控引用 `p_i_f`。hcur_sql 只含
    // `$v_p_i_flag`——子串匹配会把 `$v_p_i_f` 并入 CTAS 绑定（多余参数 →
    // 物化失败 → HybridHcurMaterializeFailed）。
    let spec = Spec {
        name: "proc_prefix_collision_rev",
        params: "p_i_f IN VARCHAR2, p_i_flag IN VARCHAR2, p_o_msg OUT VARCHAR2",
        cursor_tail: " WHERE tag = p_i_flag ORDER BY seq",
        bond_filter: "",
        gate2_cond: "p_i_f",
        l1: "p_o_msg := 'miss:L1'",
        insert_tag: "v_gate",
    };
    assert_case(&Case {
        name: "proc_prefix_collision_rev",
        proc: proc(&spec),
        args: vec![sv_s("g"), sv_s("in"), SpinValue::Null],
        inputs: vec!["p_i_f", "p_i_flag"],
        plain: expected(plain_seeds(), std_rows_filtered("G1"), "miss:L1"),
        hyb: expected(dup_seeds(), std_dup_rows_filtered_gate(), "miss:L1"),
    });
}

#[test]
fn should_not_bind_placeholder_text_inside_string_literal() {
    // 字面量边界：INSERT `tag` 列为字符串字面量 `'$v_p_i_lit'`，而形参
    // `p_i_lit` 仅在游标 WHERE 被引用。批写/段 SQL 含该字面量文本但不以
    // token 引用——裸 `contains` 会给读 `__sd_hcur_N` 的批写 SQL 多传
    // `$v_p_i_lit`（KERNEL-0010）。
    let spec = Spec {
        name: "proc_literal_placeholder",
        params: "p_i_lit IN VARCHAR2, p_o_msg OUT VARCHAR2",
        cursor_tail: " WHERE tag = p_i_lit ORDER BY seq",
        bond_filter: "",
        gate2_cond: "'g'",
        l1: "p_o_msg := 'miss:L1'",
        insert_tag: "'$v_p_i_lit'",
    };
    assert_case(&Case {
        name: "proc_literal_placeholder",
        proc: proc(&spec),
        args: vec![sv_s("in"), SpinValue::Null],
        inputs: vec!["p_i_lit"],
        plain: expected(plain_seeds(), std_rows_filtered("$v_p_i_lit"), "miss:L1"),
        hyb: expected(dup_seeds(), std_dup_rows_filtered("$v_p_i_lit"), "miss:L1"),
    });
}
