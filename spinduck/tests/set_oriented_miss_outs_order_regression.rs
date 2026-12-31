//! 同目标双 `miss_outs` 跨 `filter_on_miss` 按 `(rn, pc)` 保序回归（CE1）：
//! 同一 OUT 变量被多个 NO_DATA_FOUND 处理器赋值（L1 在前、L3 在后），中间夹
//! 跳行门控查找时，最终生效值须按字典序最大 `(cursor_rn, stmt_pc)` 胜出——
//! 游标行号靠后者胜出，同行内语句 pc 靠后者胜出。逐值对账
//! `SetOriented::BatchAtomic` vs `SetOriented::Off` 的结果表行、行序与 OUT 参数，
//! 并显式断言真正进入 `Converted` 的具体形态。共享 fixture 见
//! `common/miss_outs_order.rs`；带游标 WHERE / 形参绑定 / 多目标等行集口径
//! 回归见 `set_oriented_miss_outs_cursor_rows_regression.rs`。

#![cfg(feature = "native")]

#[path = "common/miss_outs_order.rs"]
mod miss_outs_order;

use miss_outs_order::{
    assert_entered_duplicate_hybrid, assert_entered_full_range_batch,
    assert_entered_pure_non_hybrid, assert_plain_matches_off, off_on, off_on_both, proc_l1_gate_l3,
    row, run_mode_args, sv_s, ProcSpec, Seeds,
};
use spinduck_core::ir::set_oriented::SetOrientedMode;
use spinduck_core::value::SpinValue;
use std::sync::LazyLock;

/// 同目标 `p_o_msg`：L1 写 'miss:L1'、L3 写 'miss:L3'（CE1 骨架）。
const CE1_MSG: ProcSpec = ProcSpec {
    name: "proc_l1_gate_l3",
    params: "p_o_msg OUT VARCHAR2",
    init: "p_o_msg := '0';",
    l1: "p_o_msg := 'miss:L1'",
    l2: "p_o_msg",
    l3: "p_o_msg := 'miss:L3'",
    cursor_tail: " ORDER BY seq",
    insert_tag: "v_gate",
};

/// 不同目标变量对照：L1 写 `p_o_a`、L3 写 `p_o_b`，互不干扰。
const CE1_AB: ProcSpec = ProcSpec {
    name: "proc_l1_a_gate_l3_b",
    params: "p_o_a OUT VARCHAR2, p_o_b OUT VARCHAR2",
    init: "p_o_a := '0'; p_o_b := '0';",
    l1: "p_o_a := 'miss:L1'",
    l2: "p_o_a",
    l3: "p_o_b := 'miss:L3'",
    cursor_tail: " ORDER BY seq",
    insert_tag: "v_gate",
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
    cursor_tail: " ORDER BY seq",
    insert_tag: "v_gate",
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
        gate2: vec![],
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
        gate2: vec![],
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
        gate2: vec![],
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
        gate2: vec![],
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
        gate2: vec![],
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
        gate2: vec![],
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
        gate2: vec![],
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
        gate2: vec![],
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
        gate2: vec![],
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
        gate2: vec![],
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
    // duplicate hybrid 形态：首行 SD dup 单行重放，段 [S1, S2] 同上；
    // 与同一份数据的 Off 基线逐值对账 rows/outs。
    let hyb_seeds = Seeds {
        bond: vec!["('SD','D1')", "('SD','D2')", "('S1','K1')", "('S2','K2')"],
        gate: vec!["('SD','GD')", "('S1','G1')"],
        miss: vec![],
        miss3: vec![],
        gate2: vec![],
        cur: vec!["(1,'SD','a')", "(2,'S1','b')", "(3,'S2','c')"],
    };
    let mut hyb_off = run_mode_args(
        SetOrientedMode::Off,
        &hyb_seeds,
        &CE1_TAG_PROC,
        name,
        &args,
        false,
    );
    hyb_off.res.outs.remove("p_i_tag");
    assert_eq!(
        hyb_off.rows,
        vec![row(1, "SD", "INIT", "GD"), row(2, "S1", "K1", "G1")],
        "Off 基线：SD 行 dup 携循环外初值，S2 行被门控跳过"
    );
    assert_eq!(hyb_off.res.outs.get("p_o_msg"), Some(&sv_s("T:miss:L1")));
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
    assert_eq!(hyb.rows, hyb_off.rows, "结果行与行序须与 Off 一致");
    assert_eq!(hyb.res.outs, hyb_off.res.outs, "OUT 须与 Off 一致");
}
