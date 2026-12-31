//! miss_out 行集口径与绑定回归（PR #75 复审 F1/F2/N1 + 覆盖补齐）：
//! - F1：`sql`/`seg_sql` 绑定按各自占位符拆分，空异常集全行批写复用已物化
//!   `__sd_hcur_N`——verbatim 游标 WHERE 含 `$v_` IN 形参时默认模式不再
//!   `KERNEL-0010`；
//! - F2：非 hybrid `miss_out.sql` 限定在精确游标行集（含 WHERE）内，普通
//!   `WHERE` 游标三形态一致且等于 `Off`；
//! - N1：出口 SQL 结构化拼装、占位符替换跳过字符串字面量——处理器赋值
//!   字面量 `'SELECT * FROM __SD_HCUR__'` 不被改写；
//! - 覆盖：靠后 NULL 覆盖先前非 NULL、单出口多目标 / 同出口重复目标、多级
//!   `filter_on_miss` + 门控 `$v_` 绑定、空游标保初值。
//!
//! 共享 fixture 见 `common/miss_outs_order.rs`；全部逐值对账 `Off` 并显式
//! 断言进入 `Converted` 的具体形态。

#![cfg(feature = "native")]

#[path = "common/miss_outs_order.rs"]
mod miss_outs_order;

use miss_outs_order::{
    assert_entered_duplicate_hybrid, assert_entered_full_range_batch,
    assert_entered_pure_non_hybrid, assert_plain_matches_off, off_on, off_on_both, proc_l1_gate_l3,
    row, run_mode_args, sv_s, ProcSpec, RunOutput, Seeds,
};
use spinduck_core::ir::set_oriented::SetOrientedMode;
use spinduck_core::value::SpinValue;

/// F1：verbatim 游标 `WHERE tag = p_i_filter`（`$v_` IN 形参），INSERT 亦以
/// 裸列引用该形参（避开"游标 WHERE 含形参但 INSERT 未引用"的既有 `plan.binds`
/// 债务，确保真实进入 miss_out 裁决；门控值 `v_gate` 不入 INSERT 仍过滤）。
const F1_PARAM: ProcSpec = ProcSpec {
    name: "proc_l1_gate_l3_pfilter",
    params: "p_i_filter IN VARCHAR2, p_o_msg OUT VARCHAR2",
    init: "p_o_msg := '0';",
    l1: "p_o_msg := 'miss:L1'",
    l2: "p_o_msg",
    l3: "p_o_msg := 'miss:L3'",
    cursor_tail: " WHERE tag = p_i_filter ORDER BY seq",
    insert_tag: "p_i_filter",
};

/// F2：普通（非 verbatim）游标带字面量 WHERE、无 ORDER BY——`cur_scan` 对
/// 此形态省略 WHERE，是改前 `miss_out.sql` 扫超集的触发条件。
const F2_WHERE: ProcSpec = ProcSpec {
    name: "proc_l1_gate_l3_wtag",
    params: "p_o_msg OUT VARCHAR2",
    init: "p_o_msg := '0';",
    l1: "p_o_msg := 'miss:L1'",
    l2: "p_o_msg",
    l3: "p_o_msg := 'miss:L3'",
    cursor_tail: " WHERE tag = 'in'",
    insert_tag: "v_gate",
};

/// N1：L3 处理器赋值字面量恰为 `'SELECT * FROM __SD_HCUR__'`。
const N1_LITERAL: ProcSpec = ProcSpec {
    name: "proc_l1_gate_l3_lit",
    params: "p_o_msg OUT VARCHAR2",
    init: "p_o_msg := '0';",
    l1: "p_o_msg := 'miss:L1'",
    l2: "p_o_msg",
    l3: "p_o_msg := 'SELECT * FROM __SD_HCUR__'",
    cursor_tail: " ORDER BY seq",
    insert_tag: "v_gate",
};

/// 靠后 pc 赋 NULL 覆盖先前非 NULL：L3 处理器赋 `NULL`。
const NULL_L3: ProcSpec = ProcSpec {
    name: "proc_l1_gate_l3_null",
    params: "p_o_msg OUT VARCHAR2",
    init: "p_o_msg := '0';",
    l1: "p_o_msg := 'miss:L1'",
    l2: "p_o_msg",
    l3: "p_o_msg := NULL",
    cursor_tail: " ORDER BY seq",
    insert_tag: "v_gate",
};

/// 同目标 `p_o_msg`：L1 写 'miss:L1'、L3 写 'miss:L3'（CE1 骨架）。
const SAME_TARGET: ProcSpec = ProcSpec {
    name: "proc_l1_gate_l3",
    params: "p_o_msg OUT VARCHAR2",
    init: "p_o_msg := '0';",
    l1: "p_o_msg := 'miss:L1'",
    l2: "p_o_msg",
    l3: "p_o_msg := 'miss:L3'",
    cursor_tail: " ORDER BY seq",
    insert_tag: "v_gate",
};

/// 单出口多目标 + 同出口重复目标：L1 处理器依次 `p_o_a := 'x'; p_o_b := 'y';
/// p_o_a := 'z'`——同一出口内按 targets 原序后写覆盖先写。
const PROC_MULTI_TARGET: &str = "\
CREATE OR REPLACE PROCEDURE proc_l0_l1_multi(p_o_a OUT VARCHAR2, p_o_b OUT VARCHAR2, p_o_msg OUT VARCHAR2) IS \
  v_kind VARCHAR2(16) := 'INIT'; v_miss VARCHAR2(16) := 'M0'; \
BEGIN \
  p_o_a := '0'; p_o_b := '0'; p_o_msg := '0'; \
  FOR r IN SELECT seq, security_id, tag FROM cur_rows ORDER BY seq LOOP \
    BEGIN \
      SELECT bond_kind INTO v_kind FROM bond_para WHERE security_id = r.security_id; \
    EXCEPTION WHEN no_data_found THEN p_o_msg := 'no0'; \
      WHEN too_many_rows THEN p_o_msg := 'dup0:' || r.security_id; END; \
    BEGIN \
      SELECT miss_kind INTO v_miss FROM miss_para WHERE security_id = r.security_id; \
    EXCEPTION WHEN no_data_found THEN \
      p_o_a := 'x'; p_o_b := 'y'; p_o_a := 'z'; END; \
    INSERT INTO dst_rows(seq, security_id, kind, tag) VALUES (r.seq, r.security_id, v_kind, r.tag); \
  END LOOP; END;";

/// 多级门控 + 门控 `$v_` 绑定：gate1（无参）→ gate2（`gate2_flag = p_i_flag`）
/// → L3。L3 出口行源须经两级门控过滤且携 `$v_p_i_flag` 绑定；两级门控值均
/// 不入 INSERT（跳行查找值不入 INSERT 仍过滤），`tag` 列直写 `p_i_flag`。
/// 游标 WHERE 亦引用 `p_i_flag`（`hcur_sql` 自带该绑定，三形态均可 Converted
/// ——不触碰"计划绑定超出 `hcur_sql` 占位符"的既有旁路债务）。
const PROC_TWO_GATES: &str = "\
CREATE OR REPLACE PROCEDURE proc_two_gates(p_i_flag IN VARCHAR2, p_o_msg OUT VARCHAR2) IS \
  v_miss VARCHAR2(16) := 'M0'; v_kind VARCHAR2(16) := 'INIT'; v_gate VARCHAR2(16) := 'G0'; \
  v_gate2 VARCHAR2(16) := 'H0'; v_m3 VARCHAR2(16) := 'X0'; \
BEGIN \
  p_o_msg := '0'; \
  FOR r IN SELECT seq, security_id, tag FROM cur_rows \
            WHERE tag = p_i_flag OR tag = 'f' ORDER BY seq LOOP \
    BEGIN \
      SELECT miss_kind INTO v_miss FROM miss_para WHERE security_id = r.security_id; \
    EXCEPTION WHEN no_data_found THEN p_o_msg := 'miss:L1'; END; \
    BEGIN \
      SELECT bond_kind INTO v_kind FROM bond_para WHERE security_id = r.security_id; \
    EXCEPTION WHEN no_data_found THEN p_o_msg := 'no2:' || r.security_id; \
      WHEN too_many_rows THEN p_o_msg := 'dup2:' || r.security_id; END; \
    BEGIN \
      SELECT gate_kind INTO v_gate FROM gate_para WHERE security_id = r.security_id; \
    EXCEPTION WHEN OTHERS THEN CONTINUE; END; \
    BEGIN \
      SELECT gate2_kind INTO v_gate2 FROM gate2_para \
       WHERE security_id = r.security_id AND gate2_flag = p_i_flag; \
    EXCEPTION WHEN OTHERS THEN CONTINUE; END; \
    BEGIN \
      SELECT m3_kind INTO v_m3 FROM miss3_para WHERE security_id = r.security_id; \
    EXCEPTION WHEN no_data_found THEN p_o_msg := 'miss:L3'; END; \
    INSERT INTO dst_rows(seq, security_id, kind, tag) \
      VALUES (r.seq, r.security_id, v_kind, p_i_flag); \
  END LOOP; END;";

/// 两级门控用例：实参 `flag` 下的 Off 基线行与期望 OUT（普通 / 含 dup 数据）。
struct GateCase {
    flag: &'static str,
    off_rows: Vec<Vec<SpinValue>>,
    expected: &'static str,
    hyb_rows: Vec<Vec<SpinValue>>,
    hyb_expected: &'static str,
}

/// 带 IN 实参的三形态：`(off, 全行批写, batch_commit 纯非 hybrid)`。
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

/// 带 IN 实参的 duplicate hybrid 形态：`(off, on)`。
fn hybrid(seeds: &Seeds, proc: &str, name: &str, args: &[SpinValue]) -> (RunOutput, RunOutput) {
    (
        run_mode_args(SetOrientedMode::Off, seeds, proc, name, args, false),
        run_mode_args(SetOrientedMode::BatchAtomic, seeds, proc, name, args, false),
    )
}

/// 两条非 hybrid 形态与 Off 逐值对账 rows/outs。
fn assert_plain_on(off: &RunOutput, on: &RunOutput, on_commit: &RunOutput) {
    for (label, on) in [("全行批写", on), ("batch_commit 纯非 hybrid", on_commit)] {
        assert_eq!(on.rows, off.rows, "{label}: 结果行与行序须与 Off 一致");
        assert_eq!(on.res.outs, off.res.outs, "{label}: OUT 须与 Off 一致");
    }
}

/// duplicate hybrid 形态与 Off 逐值对账 rows/outs。
fn assert_hybrid_on(off: &RunOutput, on: &RunOutput, segments: usize, replays: usize) {
    assert_entered_duplicate_hybrid(&on.fx, segments, replays);
    assert_eq!(on.rows, off.rows, "结果行与行序须与 Off 一致");
    assert_eq!(on.res.outs, off.res.outs, "OUT 须与 Off 一致");
}

#[test]
fn should_bind_cursor_where_param_in_full_range_batch() {
    // F1：改前默认模式（空异常集全行批写）seg_sql 的绑定收集覆盖 binds，
    // `sql` 缺 `$v_p_i_filter` 报 KERNEL-0010。
    let proc = proc_l1_gate_l3(F1_PARAM);
    let name = F1_PARAM.name;
    let args = [sv_s("in"), SpinValue::Null];
    let seeds = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')", "('S3','K3')"],
        gate: vec!["('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec!["(2,'S1','in')", "(3,'S2','in')", "(4,'S3','out')"],
    };
    let (off, on, on_commit) = shapes(&seeds, &proc, name, &args);
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_eq!(
        off.rows,
        vec![row(2, "S1", "K1", "in")],
        "Off 基线：游标 WHERE 滤掉 'out' 行，S2 被门控跳过"
    );
    assert_eq!(off.res.outs.get("p_o_msg"), Some(&sv_s("miss:L1")));
    assert_plain_on(&off, &on, &on_commit);
    // duplicate hybrid：首行 SD dup 单行重放，段 [S1, S2] 同上。
    let hyb_seeds = Seeds {
        bond: vec![
            "('SD','D1')",
            "('SD','D2')",
            "('S1','K1')",
            "('S2','K2')",
            "('S3','K3')",
        ],
        gate: vec!["('SD','GD')", "('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec![
            "(1,'SD','in')",
            "(2,'S1','in')",
            "(3,'S2','in')",
            "(4,'S3','out')",
        ],
    };
    let (hoff, hyb) = hybrid(&hyb_seeds, &proc, name, &args);
    assert_eq!(
        hoff.rows,
        vec![row(1, "SD", "INIT", "in"), row(2, "S1", "K1", "in")]
    );
    assert_eq!(hoff.res.outs.get("p_o_msg"), Some(&sv_s("miss:L1")));
    assert_hybrid_on(&hoff, &hyb, 1, 1);
}

#[test]
fn should_restrict_miss_out_to_cursor_where_rows() {
    // F2：改前非 hybrid `sql` 复用省略 WHERE 的 cur_scan，游标外行 (3,'S2','out')
    // 被编成 rn=1 让 L1 误胜（'miss:L1'）；duplicate hybrid 读带 WHERE 的
    // `__sd_hcur_N` 改前即正确，一并锁定。
    let proc = proc_l1_gate_l3(F2_WHERE);
    let name = F2_WHERE.name;
    let seeds = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')"],
        gate: vec!["('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec!["(2,'S1','in')", "(3,'S2','out')"],
    };
    let (off, on, on_commit) = off_on_both(&seeds, &proc, name, 1);
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_plain_matches_off(
        &off,
        &on,
        &on_commit,
        vec![row(2, "S1", "K1", "G1")],
        &[("p_o_msg", "miss:L3")],
    );
    let hyb_seeds = Seeds {
        bond: vec!["('SD','D1')", "('SD','D2')", "('S1','K1')", "('S2','K2')"],
        gate: vec!["('SD','GD')", "('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec!["(1,'SD','in')", "(2,'S1','in')", "(3,'S2','out')"],
    };
    let (hoff, hyb) = off_on(&hyb_seeds, &proc, name, 1);
    assert_eq!(
        hoff.rows,
        vec![row(1, "SD", "INIT", "GD"), row(2, "S1", "K1", "G1")]
    );
    assert_eq!(hoff.res.outs.get("p_o_msg"), Some(&sv_s("miss:L3")));
    assert_hybrid_on(&hoff, &hyb, 1, 1);
}

#[test]
fn should_not_rewrite_hcur_placeholder_inside_string_literal() {
    // N1：改前 duplicate hybrid 下 `seg.replacen("SELECT * FROM __SD_HCUR__", …)`
    // 先命中 SELECT 列表字面量，p_o_msg 被污染为 WITH 文本且门控失效。
    let proc = proc_l1_gate_l3(N1_LITERAL);
    let name = N1_LITERAL.name;
    let literal = "SELECT * FROM __SD_HCUR__";
    let seeds = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')"],
        gate: vec!["('S1','G1')", "('S2','G2')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec!["(2,'S1','b')", "(3,'S2','c')"],
    };
    let (off, on, on_commit) = off_on_both(&seeds, &proc, name, 1);
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_plain_matches_off(
        &off,
        &on,
        &on_commit,
        vec![row(2, "S1", "K1", "G1"), row(3, "S2", "K2", "G2")],
        &[("p_o_msg", literal)],
    );
    let hyb_seeds = Seeds {
        bond: vec!["('SD','D1')", "('SD','D2')", "('S1','K1')", "('S2','K2')"],
        gate: vec!["('SD','GD')", "('S1','G1')", "('S2','G2')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec!["(1,'SD','a')", "(2,'S1','b')", "(3,'S2','c')"],
    };
    let (hoff, hyb) = off_on(&hyb_seeds, &proc, name, 1);
    assert_eq!(
        hoff.rows,
        vec![
            row(1, "SD", "INIT", "GD"),
            row(2, "S1", "K1", "G1"),
            row(3, "S2", "K2", "G2"),
        ]
    );
    assert_eq!(hoff.res.outs.get("p_o_msg"), Some(&sv_s(literal)));
    assert_hybrid_on(&hoff, &hyb, 1, 1);
}

#[test]
fn should_let_later_null_override_earlier_non_null() {
    // 靠后行（行 3 过门控）靠后 pc 赋 NULL 覆盖先前非 NULL：gate 仅 S2。
    let proc = proc_l1_gate_l3(NULL_L3);
    let name = NULL_L3.name;
    let seeds = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')"],
        gate: vec!["('S2','G2')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec!["(2,'S1','b')", "(3,'S2','c')"],
    };
    let (off, on, on_commit) = off_on_both(&seeds, &proc, name, 1);
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_eq!(off.rows, vec![row(3, "S2", "K2", "G2")]);
    assert_eq!(off.res.outs.get("p_o_msg"), Some(&SpinValue::Null));
    assert_plain_on(&off, &on, &on_commit);
    assert_eq!(on.res.outs.get("p_o_msg"), Some(&SpinValue::Null));
    let hyb_seeds = Seeds {
        bond: vec!["('SD','D1')", "('SD','D2')", "('S1','K1')", "('S2','K2')"],
        gate: vec!["('SD','GD')", "('S2','G2')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec!["(1,'SD','a')", "(2,'S1','b')", "(3,'S2','c')"],
    };
    let (hoff, hyb) = off_on(&hyb_seeds, &proc, name, 1);
    assert_eq!(
        hoff.rows,
        vec![row(1, "SD", "INIT", "GD"), row(3, "S2", "K2", "G2")]
    );
    assert_eq!(hoff.res.outs.get("p_o_msg"), Some(&SpinValue::Null));
    assert_hybrid_on(&hoff, &hyb, 1, 1);
}

#[test]
fn should_apply_all_targets_of_single_outlet_in_order() {
    // 单出口多目标 + 同出口重复目标：p_o_a 后写 'z' 覆盖 'x'，p_o_b = 'y'。
    const NAME: &str = "proc_l0_l1_multi";
    let seeds = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')"],
        gate: vec![],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec!["(2,'S1','b')", "(3,'S2','c')"],
    };
    let (off, on, on_commit) = off_on_both(&seeds, PROC_MULTI_TARGET, NAME, 3);
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_plain_matches_off(
        &off,
        &on,
        &on_commit,
        vec![row(2, "S1", "K1", "b"), row(3, "S2", "K2", "c")],
        &[("p_o_a", "z"), ("p_o_b", "y"), ("p_o_msg", "0")],
    );
    let hyb_seeds = Seeds {
        bond: vec!["('SD','D1')", "('SD','D2')", "('S1','K1')", "('S2','K2')"],
        gate: vec![],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec!["(1,'SD','a')", "(2,'S1','b')", "(3,'S2','c')"],
    };
    let (hoff, hyb) = off_on(&hyb_seeds, PROC_MULTI_TARGET, NAME, 3);
    assert_eq!(
        hoff.rows,
        vec![
            row(1, "SD", "INIT", "a"),
            row(2, "S1", "K1", "b"),
            row(3, "S2", "K2", "c"),
        ]
    );
    assert_eq!(hoff.res.outs.get("p_o_msg"), Some(&sv_s("dup0:SD")));
    assert_hybrid_on(&hoff, &hyb, 1, 1);
}

#[test]
fn should_bind_gate_filter_param_in_gated_miss_out() {
    // 两级门控：gate1 全过，gate2 按 `gate2_flag = p_i_flag` 过滤。游标
    // `tag = p_i_flag OR tag = 'f'`：'f' 时游标 = [SD, S1]，S1 被 gate2 跳过
    // （L1 胜 'miss:L1'）；'g' 时游标 = [SD, S1, S2]，SD 被 gate2 跳过、
    // S1/S2 过门控（L3 胜 'miss:L3'）——实参经门控 `$v_` 绑定翻转结果。
    const NAME: &str = "proc_two_gates";
    let base = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')"],
        gate: vec!["('S1','G1')", "('S2','G2')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec!["('S1','H1','g')", "('S2','H2','g')"],
        cur: vec!["(2,'S1','f')", "(3,'S2','g')"],
    };
    let hyb = Seeds {
        bond: vec!["('SD','D1')", "('SD','D2')", "('S1','K1')", "('S2','K2')"],
        gate: vec!["('SD','GD')", "('S1','G1')", "('S2','G2')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec!["('SD','HD','f')", "('S1','H1','g')", "('S2','H2','g')"],
        cur: vec!["(1,'SD','f')", "(2,'S1','f')", "(3,'S2','g')"],
    };
    let cases = [
        GateCase {
            flag: "f",
            off_rows: vec![],
            expected: "miss:L1",
            hyb_rows: vec![row(1, "SD", "INIT", "f")],
            hyb_expected: "miss:L1",
        },
        GateCase {
            flag: "g",
            off_rows: vec![row(2, "S1", "K1", "g"), row(3, "S2", "K2", "g")],
            expected: "miss:L3",
            hyb_rows: vec![row(2, "S1", "K1", "g"), row(3, "S2", "K2", "g")],
            hyb_expected: "miss:L3",
        },
    ];
    for GateCase {
        flag,
        off_rows,
        expected,
        hyb_rows,
        hyb_expected,
    } in cases
    {
        let args = [sv_s(flag), SpinValue::Null];
        let (off, on, on_commit) = shapes(&base, PROC_TWO_GATES, NAME, &args);
        assert_entered_full_range_batch(&on.fx);
        assert_entered_pure_non_hybrid(&on_commit.fx);
        assert_eq!(off.rows, off_rows, "Off 基线 p_i_flag={flag}");
        assert_eq!(off.res.outs.get("p_o_msg"), Some(&sv_s(expected)));
        assert_plain_on(&off, &on, &on_commit);
        let (hoff, on_hyb) = hybrid(&hyb, PROC_TWO_GATES, NAME, &args);
        assert_eq!(hoff.rows, hyb_rows, "Off 基线（dup）p_i_flag={flag}");
        assert_eq!(hoff.res.outs.get("p_o_msg"), Some(&sv_s(hyb_expected)));
        assert_hybrid_on(&hoff, &on_hyb, 1, 1);
    }
}

#[test]
fn should_keep_initial_value_on_empty_cursor() {
    // 空游标：批写 0 行、出口查询无 miss 行，OUT 保持初值 '0'。
    let proc = proc_l1_gate_l3(SAME_TARGET);
    let seeds = Seeds {
        bond: vec!["('S1','K1')", "('S2','K2')"],
        gate: vec!["('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec![],
    };
    let (off, on, on_commit) = off_on_both(&seeds, &proc, SAME_TARGET.name, 1);
    assert_entered_full_range_batch(&on.fx);
    assert_entered_pure_non_hybrid(&on_commit.fx);
    assert_plain_matches_off(&off, &on, &on_commit, vec![], &[("p_o_msg", "0")]);
}
