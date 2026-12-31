//! 混合批写段 `Frame` 同步执行（#65 尾注独立正确性修复）：
//! 在每个非空批写段 `[lo, hi)` 执行完成后，按游标 `__sd_rn` 保序把
//! 段内最后生效的查找变量值（含精确 `NULL`）与段内 `miss_outs` 回写到
//! 运行期 `Frame`，消除紧随异常行读到过期 carryover 值与尾部 `miss_outs`
//! 覆盖更晚异常行 OUT 输出的两类语义偏差。
//! `miss_out` 候选裁决（CE1）由非混合/混合两条路径共用：同目标变量的
//! 多个出口按 `(cursor_rn, stmt_pc)` 字典序最大者胜出。

use super::Engine;
use crate::catalog::CompiledRoutine;
use crate::error::EngineError;
use crate::ir::set_oriented::ConversionPlan;
use crate::ir::VarName;
use crate::runtime::Frame;
use crate::value::SpinValue;
use std::collections::BTreeMap;

/// miss_out 出口查询的扫描区间：`Full` 用非混合 `miss_out.sql`（全游标），
/// `Segment(lo, hi)` 用混合段模板替换 `[__SD_LO__, __SD_HI__)`。
#[derive(Clone, Copy)]
pub(super) enum MissOutScan {
    Full,
    Segment(u64, u64),
}

impl Engine {
    /// 同步混合批写段 `[lo, hi)` 对运行期 `Frame` 的标量写入：
    /// 1) 按查找程序序回写段内最后一条生效行的 lookup 目标变量（含 `NULL`）；
    /// 2) 回写段内触发的 `miss_outs` OUT / 标量目标变量（同目标按
    ///    `(rn, pc)` 最大者胜出）。
    pub(super) fn sync_hybrid_segment_frame(
        &self,
        plan: &ConversionPlan,
        routine: &CompiledRoutine,
        frame: &mut Frame,
        lo: u64,
        hi: u64,
    ) -> Result<(), EngineError> {
        let lo_s = lo.to_string();
        let hi_s = hi.to_string();
        let loose = self.catalog.sql_rules().implicit_assignment_loose;
        for sync in &plan.hybrid_frame_syncs {
            let sql = sync
                .sql
                .replace("__SD_LO__", &lo_s)
                .replace("__SD_HI__", &hi_s);
            debug_assert!(!sql.contains("__SD_"));
            let bm = crate::runtime::interp::resolve_binds(&sync.binds, frame)?;
            let mut stream = self.ex.query(&sql, &bm)?;
            if let Some(val) = stream
                .fetch_many(1)
                .into_iter()
                .next()
                .and_then(|r| r.into_iter().next())
            {
                set_coerced(frame, routine, loose, &sync.var, val)?;
            }
        }
        for (var, val) in self.miss_out_winners(plan, frame, MissOutScan::Segment(lo, hi))? {
            set_coerced(frame, routine, loose, &var, val)?;
        }
        Ok(())
    }

    /// miss_out 候选收集与裁决（CE1）：逐条执行出口查询，每条取回
    /// `(rn, vals...)`——`rn` 为该出口在扫描区间内最后一条 miss 行的游标
    /// 序号（SQL 已按 `__sd_rn DESC LIMIT 1` 取最后一条，并经前序跳行
    /// 门控过滤）。同一目标变量被多个出口赋值时按 `(rn, pc)` 字典序最大者
    /// 胜出：游标行号靠后者胜出（后行触发的处理器赋值覆盖前行），同行内
    /// 语句 pc 靠后者胜出（后执行的处理器覆盖先执行的）；同一出口内按
    /// `targets` 原序后写覆盖先写。返回 `(变量, 值)` 列表（按变量名序），
    /// 出口查询无 trace 埋点（与既有口径一致）。
    pub(super) fn miss_out_winners(
        &self,
        plan: &ConversionPlan,
        frame: &Frame,
        scan: MissOutScan,
    ) -> Result<Vec<(VarName, SpinValue)>, EngineError> {
        let mut best: BTreeMap<VarName, ((i64, usize), SpinValue)> = BTreeMap::new();
        for mo in &plan.miss_outs {
            let sql = miss_out_sql(mo, scan)?;
            let bm = crate::runtime::interp::resolve_binds(&mo.binds, frame)?;
            let mut stream = self.ex.query(&sql, &bm)?;
            let Some(row) = stream.fetch_many(1).into_iter().next() else {
                continue;
            };
            let Some(SpinValue::Int(rn)) = row.first() else {
                return Err(EngineError::invariant(
                    32,
                    "miss_out row missing cursor __sd_rn",
                ));
            };
            let key = (*rn, mo.pc);
            for (var, val) in mo.targets.iter().zip(row.iter().skip(1)) {
                if best.get(var).is_none_or(|(k, _)| *k <= key) {
                    best.insert(var.clone(), (key, val.clone()));
                }
            }
        }
        Ok(best.into_iter().map(|(var, (_, val))| (var, val)).collect())
    }
}

/// 按扫描区间装配 miss_out 查询文本；混合段模板缺失为计划期缺陷。
fn miss_out_sql(
    mo: &crate::ir::set_oriented::MissOut,
    scan: MissOutScan,
) -> Result<String, EngineError> {
    let MissOutScan::Segment(lo, hi) = scan else {
        return Ok(mo.sql.clone());
    };
    let tmpl = mo
        .seg_sql
        .as_deref()
        .ok_or_else(|| EngineError::invariant(32, "hybrid plan miss_out missing seg_sql"))?;
    let sql = tmpl
        .replace("__SD_LO__", &lo.to_string())
        .replace("__SD_HI__", &hi.to_string());
    debug_assert!(!sql.contains("__SD_"));
    Ok(sql)
}

fn set_coerced(
    frame: &mut Frame,
    routine: &CompiledRoutine,
    loose: bool,
    var: &VarName,
    val: SpinValue,
) -> Result<(), EngineError> {
    let coerced = crate::value::coerce_for_slot(&val, routine.prog.var_types.get(&var.0), loose)?;
    frame.set(var, coerced);
    Ok(())
}
