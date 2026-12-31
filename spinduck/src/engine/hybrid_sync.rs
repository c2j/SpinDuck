//! 混合批写段 `Frame` 同步执行（#65 尾注独立正确性修复）：
//! 在每个非空批写段 `[lo, hi)` 执行完成后，按游标 `__sd_rn` 保序把
//! 段内最后生效的查找变量值（含精确 `NULL`）与段内 `miss_outs` 回写到
//! 运行期 `Frame`，消除紧随异常行读到过期 carryover 值与尾部 `miss_outs`
//! 覆盖更晚异常行 OUT 输出的两类语义偏差。

use super::Engine;
use crate::catalog::CompiledRoutine;
use crate::error::EngineError;
use crate::ir::set_oriented::ConversionPlan;
use crate::ir::VarName;
use crate::runtime::Frame;
use crate::value::SpinValue;

impl Engine {
    /// 同步混合批写段 `[lo, hi)` 对运行期 `Frame` 的标量写入：
    /// 1) 按查找程序序回写段内最后一条生效行的 lookup 目标变量（含 `NULL`）；
    /// 2) 按查找程序序回写段内触发的 `miss_outs` OUT / 标量目标变量。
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
        for mo in &plan.miss_outs {
            let tmpl = mo.seg_sql.as_deref().ok_or_else(|| {
                EngineError::invariant(32, "hybrid plan miss_out missing seg_sql")
            })?;
            let sql = tmpl.replace("__SD_LO__", &lo_s).replace("__SD_HI__", &hi_s);
            debug_assert!(!sql.contains("__SD_"));
            let bm = crate::runtime::interp::resolve_binds(&mo.binds, frame)?;
            let mut stream = self.ex.query(&sql, &bm)?;
            if let Some(row) = stream.fetch_many(1).into_iter().next() {
                for (var, val) in mo.targets.iter().zip(row) {
                    set_coerced(frame, routine, loose, var, val)?;
                }
            }
        }
        Ok(())
    }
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
