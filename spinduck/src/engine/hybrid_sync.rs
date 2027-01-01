//! 混合批写段 `Frame` 同步执行（#65 尾注独立正确性修复）：
//! 在每个非空批写段 `[lo, hi)` 执行完成后，按游标 `__sd_rn` 保序把
//! 段内最后生效的查找变量值（含精确 `NULL`）与段内 `miss_outs` 回写到
//! 运行期 `Frame`，消除紧随异常行读到过期 carryover 值与尾部 `miss_outs`
//! 覆盖更晚异常行 OUT 输出的两类语义偏差。
//! `miss_out` 候选裁决（CE1）由非混合/混合两条路径共用：同目标变量的
//! 多个出口按 `(cursor_rn, stmt_pc)` 字典序最大者胜出。混合物化表占位符
//! `__SD_HCUR__` 的引号感知替换（`substitute_hcur` / `replace_outside_literals`）
//! 与物化 CTAS 的按 SQL 引用过滤绑定（`hcur_bind_map`）亦在此承载。

use super::Engine;
use crate::catalog::CompiledRoutine;
use crate::error::EngineError;
use crate::exec::BindMap;
use crate::ir::set_oriented::{
    used_binds, ConversionPlan, HybridSpec, MissOut, SD_RANGE_PLACEHOLDER,
};
use crate::ir::{BindSrc, VarName};
use crate::runtime::Frame;
use crate::value::SpinValue;
use std::collections::BTreeMap;

/// miss_out 出口查询的扫描区间：
/// - `Full`：纯非 hybrid 计划，执行 `miss_out.sql`（精确游标行集外包
///   `__sd_rn`，全游标无界）；
/// - `FullHcur`：混合计划空异常集全行批写，复用已物化的 `__sd_hcur_N`
///   执行无界 `seg_sql`（省略边界谓词——`__sd_rn` 为有符号 BIGINT，不用
///   上界字面量避免溢出）；
/// - `Segment(lo, hi)`：混合批写段，`seg_sql` 带 `[lo, hi)` 段谓词。
#[derive(Clone, Copy)]
pub(super) enum MissOutScan {
    Full,
    FullHcur,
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
            let MissOutQuery { sql, binds } = miss_out_query(mo, scan)?;
            let bm = crate::runtime::interp::resolve_binds(binds, frame)?;
            let mut stream = self.ex.query(&sql, &bm)?;
            let Some(row) = stream.fetch_many(1).into_iter().next() else {
                continue;
            };
            let rn = miss_out_rn(mo, &row)?;
            let key = (rn, mo.pc);
            for (var, val) in mo.targets.iter().zip(row.iter().skip(1)) {
                if best.get(var).is_none_or(|(k, _)| *k <= key) {
                    best.insert(var.clone(), (key, val.clone()));
                }
            }
        }
        Ok(best.into_iter().map(|(var, (_, val))| (var, val)).collect())
    }
}

/// miss_out 出口查询文本与对应绑定集（`sql` 配 `binds`，`seg_sql` 配
/// `seg_binds`——两条 SQL 占位符集合不同，不可共用）。
struct MissOutQuery<'a> {
    sql: String,
    binds: &'a [(String, BindSrc)],
}

/// 按扫描区间装配 miss_out 查询；混合模板缺失为计划期缺陷。
/// `__SD_RANGE__` 占位符：段 = 带界谓词，全行 = 空串。
fn miss_out_query(mo: &MissOut, scan: MissOutScan) -> Result<MissOutQuery<'_>, EngineError> {
    if let MissOutScan::Full = scan {
        return Ok(MissOutQuery {
            sql: mo.sql.clone(),
            binds: &mo.binds,
        });
    }
    let tmpl = mo
        .seg_sql
        .as_deref()
        .ok_or_else(|| EngineError::invariant(32, "hybrid plan miss_out missing seg_sql"))?;
    let range = match scan {
        MissOutScan::Segment(lo, hi) => {
            format!(" AND _cur.__sd_rn >= {lo} AND _cur.__sd_rn < {hi}")
        }
        _ => String::new(),
    };
    let sql = replace_outside_literals(tmpl, SD_RANGE_PLACEHOLDER, &range);
    debug_assert!(
        !has_placeholder_outside_literals(&sql),
        "miss_out seg_sql 占位符未替换: {sql}"
    );
    Ok(MissOutQuery {
        sql,
        binds: &mo.seg_binds,
    })
}

/// SQL 结构位置（字符串字面量之外）是否仍含 `__SD_` 占位符：处理器赋值
/// 字面量可合法含同形文本（如 `'SELECT * FROM __SD_HCUR__'`），裸
/// `contains` 会误判。
fn has_placeholder_outside_literals(sql: &str) -> bool {
    replace_outside_literals(sql, "__SD_", "").len() != sql.len()
}

/// 出口返回行的游标序号校验（比照 `entry::exc_rows`）：首列须为非负
/// BIGINT `__sd_rn`，且行宽恰为 `targets.len() + 1`——违背即 ENG-0032，
/// 不经 `zip` 静默截断。
fn miss_out_rn(mo: &MissOut, row: &[SpinValue]) -> Result<i64, EngineError> {
    match row.first() {
        Some(SpinValue::Int(rn)) if *rn >= 0 && row.len() == mo.targets.len() + 1 => Ok(*rn),
        _ => Err(EngineError::invariant(
            32,
            "miss_out row missing cursor __sd_rn or column width mismatch",
        )),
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

/// 混合物化表占位符替换（跳过单引号字符串字面量，`''` 为转义）：
/// `__SD_HCUR__` 只在 SQL 结构位置（表名）被替换为会话唯一临时表名，
/// 处理器赋值等字符串字面量内的同形文本原样保留——无引号感知的
/// `str::replace` 会把 `'SELECT * FROM __SD_HCUR__'` 这类字面量静默改写。
/// 逐字节扫描但按 UTF-8 字符边界复制（与 `rename_cursor_fn_cache` 同法）。
fn replace_outside_literals(sql: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut in_lit = false;
    let mut i = 0;
    while i < sql.len() {
        if sql.as_bytes()[i] == b'\'' {
            out.push('\'');
            i += 1;
            if in_lit && sql.as_bytes().get(i) == Some(&b'\'') {
                out.push('\'');
                i += 1;
            } else {
                in_lit = !in_lit;
            }
            continue;
        }
        if !in_lit && sql[i..].starts_with(from) {
            out.push_str(to);
            i += from.len();
            continue;
        }
        let len = sql[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&sql[i..i + len]);
        i += len;
    }
    out
}

/// 混合物化表占位符 `__SD_HCUR__` → 会话唯一临时表名（计划全部 SQL 字段：
/// 批写/段模板/异常守卫/Frame 同步/miss_out 段模板；`route_alt` 仅入口期
/// 消费，不再执行，不替换）。替换跳过单引号字符串字面量——占位符只在
/// SQL 结构位置（表名）出现才替换，处理器赋值等字面量内的同形文本原样保留。
pub(super) fn substitute_hcur(plan: &ConversionPlan, name: &str) -> ConversionPlan {
    let sub =
        |sql: &str| replace_outside_literals(sql, crate::ir::set_oriented::SD_HCUR_TABLE, name);
    let mut p = plan.clone();
    p.sql = sub(&p.sql);
    if let Some(seg) = &mut p.seg_sql {
        *seg = sub(seg);
    }
    for (sql, _) in &mut p.exc_guards {
        *sql = sub(sql);
    }
    for s in &mut p.hybrid_frame_syncs {
        s.sql = sub(&s.sql);
    }
    for mo in &mut p.miss_outs {
        if let Some(seg) = &mut mo.seg_sql {
            *seg = sub(seg);
        }
    }
    p
}

/// `sd_cur` 物化 CTAS（`materialize_hcur` 入口物化 / `ensure_hcur` 重建）的
/// 按名绑定：`hcur_sql` 只含游标行集的占位符，门控谓词 / INSERT / 查找过滤
/// 独占的 `$v_` 形参不在其中——按 SQL 实际引用过滤 `plan.binds` 后再解析
/// （`used_binds`）。整份直传会以多余命名参数让 CTAS 失败，静默退化为
/// `HybridHcurMaterializeFailed` 串行回退（`Converted` 降级）；被引用而
/// 绑定集缺失的占位符仍原样暴露给内核。
pub(super) fn hcur_bind_map(
    spec: &HybridSpec,
    plan: &ConversionPlan,
    frame: &Frame,
) -> Result<BindMap, EngineError> {
    crate::runtime::interp::resolve_binds(&used_binds(&spec.hcur_sql, &plan.binds), frame)
}
