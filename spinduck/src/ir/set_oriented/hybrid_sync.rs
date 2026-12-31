//! 混合批写段 `Frame` 查找同步 SQL 构造（#65 尾注独立正确性修复）：
//! 每个批写段 `[lo, hi)` 执行完成后，按 `__sd_rn DESC LIMIT 1` 取回段内
//! 最后一条生效行的查找目标值写回运行期 `Frame`（含精确 `NULL` 值语义）；
//! 并装配 miss 仿真标量出口 `miss_out` 的非混合 `sql` 与混合 `seg_sql`
//! ——`_cur` 行源按前序 `filter_on_miss`（跳行查找）门控过滤：被前序跳行
//! 过滤的行不得触发门控之后的 miss 回填（CE1 同目标双出口按 `(rn, pc)`
//! 保序）。全部结构化拼装，不对 SQL 文本做替换。

use super::entry;
use super::hybrid::FrameSync;
use super::lookup::{typed_case, MissOut, ResolvedLookup};
use super::{shape, BindSrc, VarName, SD_HCUR_TABLE, SD_RANGE_PLACEHOLDER};

/// 占位符绑定列表（按名）。
type BindList = Vec<(String, BindSrc)>;

/// miss_out 出口装配素材：精确游标行集（`cursor_rows`，含 WHERE）与计划
/// 全量绑定。
pub(super) struct MissOutCtx<'a> {
    pub cursor_rows: &'a str,
    pub plan_binds: &'a [(String, BindSrc)],
}

/// 统一装配计划的 miss_out 出口（非混合 `sql` 恒有；混合计划另带 `seg_sql`）
/// 与按各 SQL 实际引用拆分的绑定；混合计划另构造批写段 `Frame` 同步查询。
/// 返回 `(miss_outs 按查找程序序, frame_syncs)`。
pub(super) fn prepare(
    hybrid_on: bool,
    projections: &[ResolvedLookup],
    ctx: &MissOutCtx<'_>,
) -> (Vec<entry::MissOut>, Vec<FrameSync>) {
    let miss_outs = compose_miss_outs(projections, hybrid_on, ctx);
    let syncs = if hybrid_on {
        build_frame_syncs(projections, ctx.plan_binds)
    } else {
        Vec::new()
    };
    (miss_outs, syncs)
}

/// 按查找程序序逐条拼装 miss_out：`_cur` 行源 = 前序 `filter_on_miss`
/// 跳行门控过滤后的行集（无前序跳行即原始行源）。非混合 `sql` 的行源为
/// 精确游标行集外包 0 基 `__sd_rn`；混合 `seg_sql` 读 `__SD_HCUR__`，
/// 段谓词由 `__SD_RANGE__` 占位符承载。
fn compose_miss_outs(
    projections: &[ResolvedLookup],
    hybrid_on: bool,
    ctx: &MissOutCtx<'_>,
) -> Vec<entry::MissOut> {
    let plain_src = rn_src(ctx.cursor_rows);
    let mut prior_skips: Vec<&ResolvedLookup> = Vec::new();
    let mut out = Vec::new();
    for l in projections {
        if let Some(raw) = &l.render.miss_out {
            let rows = |base: &str| match prior_skips.is_empty() {
                true => base.to_string(),
                false => gated_cursor_rows(&prior_skips, projections, base),
            };
            let sql = miss_out_sql(&rows(&plain_src), &raw.join, &raw.exprs, "");
            let seg_sql = hybrid_on.then(|| {
                miss_out_sql(
                    &rows(&hcur_rows()),
                    &raw.join,
                    &raw.exprs,
                    SD_RANGE_PLACEHOLDER,
                )
            });
            let (binds, seg_binds) = split_binds(&sql, seg_sql.as_deref(), raw, ctx.plan_binds);
            out.push(entry::MissOut {
                pc: raw.pc,
                targets: raw.targets.clone(),
                sql,
                seg_sql,
                binds,
                seg_binds,
            });
        }
        if l.filter_on_miss {
            prior_skips.push(l);
        }
    }
    out
}

/// 混合出口的 `_cur` 行源：引擎物化的 `sd_cur` 临时表（`__sd_rn` 已赋）。
fn hcur_rows() -> String {
    format!("SELECT * FROM {SD_HCUR_TABLE}")
}

/// miss_out 查询：`SELECT _cur.__sd_rn, {exprs} FROM ({rows}) _cur{join}
/// WHERE _b.__cnt IS NULL{range} ORDER BY _cur.__sd_rn DESC LIMIT 1`——首列
/// 为该出口最后一条 miss 行的游标序号。
fn miss_out_sql(rows: &str, join: &str, exprs: &str, range: &str) -> String {
    format!(
        "SELECT _cur.__sd_rn, {exprs} FROM ({rows}) _cur{join} WHERE _b.__cnt IS NULL{range} ORDER BY _cur.__sd_rn DESC LIMIT 1"
    )
}

/// 非混合 `_cur` 行源：精确游标行集外包 0 基 `__sd_rn`（与混合物化
/// `sd_cur_rows` 同口径，按游标扫描序赋一次）。
fn rn_src(cursor_rows: &str) -> String {
    format!("SELECT *, ROW_NUMBER() OVER () - 1 AS __sd_rn FROM ({cursor_rows}) _rn")
}

/// 按 `sql` / `seg_sql` 各自实际引用的占位符拆分绑定（`duckdb-rs` 同时
/// 拒绝缺失与多余参数，两条 SQL 占位符集合不同，不可共用）：
/// `seg_binds` 先从基础绑定收集，再以 `sql` 过滤出 `binds`。门控谓词与
/// 游标 WHERE 可引入前序跳行查找/游标查询的 `$v_` 形参绑定，按 token
/// 出现情况从全量计划绑定补齐（与守卫 fill_binds 同口径）。
fn split_binds(
    sql: &str,
    seg_sql: Option<&str>,
    raw: &MissOut,
    plan_binds: &[(String, BindSrc)],
) -> (BindList, BindList) {
    let seg_binds = seg_sql.map_or_else(Vec::new, |seg| {
        collect_used_binds(seg, plan_binds, &raw.binds)
    });
    let binds = collect_used_binds(sql, plan_binds, &raw.binds);
    (binds, seg_binds)
}

/// 为混合计划构造批写段 `Frame` 同步查询列表（按查找程序序）。
/// 跳过内联提升合成变量（`__sd_*`）与无列类型 `case_sink`。
fn build_frame_syncs(
    projections: &[ResolvedLookup],
    plan_binds: &[(String, BindSrc)],
) -> Vec<FrameSync> {
    let mut out = Vec::new();
    let mut prior_skips: Vec<&ResolvedLookup> = Vec::new();
    for l in projections {
        if !l.var.0.starts_with("__sd_") && l.case_sink.is_none() {
            out.push(build_one(l, projections, &prior_skips, plan_binds));
        }
        if l.filter_on_miss {
            prior_skips.push(l);
        }
    }
    out
}
fn build_one(
    l: &ResolvedLookup,
    all: &[ResolvedLookup],
    prior_skips: &[&ResolvedLookup],
    plan_binds: &[(String, BindSrc)],
) -> FrameSync {
    let mut ctes = Vec::new();
    let mut joins = Vec::new();
    for s in prior_skips {
        register_lookup(s, all, &mut ctes, &mut joins);
    }
    let mut preds: Vec<String> = prior_skips.iter().map(|s| s.render.hit.clone()).collect();
    let select_expr = if l.entry_guard || l.filter_on_miss {
        register_lookup(l, all, &mut ctes, &mut joins);
        preds.push(l.render.hit.clone());
        l.render.value.clone()
    } else {
        let members: Vec<&ResolvedLookup> = all.iter().filter(|m| m.group == l.group).collect();
        for m in &members {
            register_lookup(m, all, &mut ctes, &mut joins);
        }
        let group_hit = members
            .iter()
            .map(|m| m.render.hit.as_str())
            .collect::<Vec<_>>()
            .join(" AND ");
        typed_case(&group_hit, &l.render.value, &l.render.default_sql, &l.kind)
    };
    preds.push("sd_cur.__sd_rn >= __SD_LO__".to_string());
    preds.push("sd_cur.__sd_rn < __SD_HI__".to_string());

    let with = std::iter::once(format!("sd_cur AS (SELECT * FROM {SD_HCUR_TABLE})"))
        .chain(ctes)
        .collect::<Vec<_>>()
        .join(", ");
    let join_sql = if joins.is_empty() {
        String::new()
    } else {
        format!(" {}", joins.join(" "))
    };
    let where_sql = preds
        .iter()
        .map(|p| format!("({p})"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let sql = format!(
        "WITH {with} SELECT {select_expr} FROM sd_cur{join_sql} WHERE {where_sql} ORDER BY sd_cur.__sd_rn DESC LIMIT 1"
    );
    let binds = collect_used_binds(&sql, plan_binds, &l.filter_binds);
    FrameSync {
        var: l.var.clone(),
        sql,
        binds,
    }
}

/// 前序跳行门控过滤后的游标行集：`cursor_rows`（物化表读取或带
/// `__sd_rn` 的游标扫描）为 `sd_cur` CTE，仅保留全部前序跳行查找命中的行。
fn gated_cursor_rows(
    skips: &[&ResolvedLookup],
    all: &[ResolvedLookup],
    cursor_rows: &str,
) -> String {
    let mut ctes = Vec::new();
    let mut joins = Vec::new();
    let mut preds = Vec::with_capacity(skips.len());
    for s in skips {
        register_lookup(s, all, &mut ctes, &mut joins);
        preds.push(format!("({})", s.render.hit));
    }
    let with = std::iter::once(format!("sd_cur AS ({cursor_rows})"))
        .chain(ctes)
        .collect::<Vec<_>>()
        .join(", ");
    let join_sql = if joins.is_empty() {
        String::new()
    } else {
        format!(" {}", joins.join(" "))
    };
    format!(
        "WITH {with} SELECT sd_cur.* FROM sd_cur{join_sql} WHERE {}",
        preds.join(" AND ")
    )
}

fn register_lookup(
    l: &ResolvedLookup,
    all: &[ResolvedLookup],
    ctes: &mut Vec<String>,
    joins: &mut Vec<String>,
) {
    let mut seen = Vec::new();
    register_rec(l, all, ctes, joins, &mut seen);
}

fn register_rec(
    l: &ResolvedLookup,
    all: &[ResolvedLookup],
    ctes: &mut Vec<String>,
    joins: &mut Vec<String>,
    seen: &mut Vec<VarName>,
) {
    if seen.contains(&l.var) {
        return;
    }
    seen.push(l.var.clone());
    for dep in &l.deps {
        if let Some(d) = all.iter().find(|x| &x.var == dep) {
            register_rec(d, all, ctes, joins, seen);
        }
    }
    if let Some(cte) = &l.render.cte {
        if !ctes.contains(cte) {
            ctes.push(cte.clone());
        }
    }
    if let Some(join) = &l.render.join {
        if !joins.contains(join) {
            joins.push(join.clone());
        }
    }
}

fn collect_used_binds(
    sql: &str,
    plan_binds: &[(String, BindSrc)],
    extra_binds: &[(String, BindSrc)],
) -> Vec<(String, BindSrc)> {
    let Some(tokens) = shape::Tokens::new(sql) else {
        return Vec::new();
    };
    let words = tokens.words();
    let mut used: Vec<(String, BindSrc)> = Vec::new();
    for (ph, src) in plan_binds.iter().chain(extra_binds.iter()) {
        if words.iter().any(|w| w == ph) && !used.iter().any(|(p, _)| p == ph) {
            used.push((ph.clone(), src.clone()));
        }
    }
    used
}
