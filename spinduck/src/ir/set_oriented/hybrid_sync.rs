//! 混合批写段 `Frame` 查找同步 SQL 构造（#65 尾注独立正确性修复）：
//! 每个批写段 `[lo, hi)` 执行完成后，按 `__sd_rn DESC LIMIT 1` 取回段内
//! 最后一条生效行的查找目标值写回运行期 `Frame`（含精确 `NULL` 值语义），
//! 并为前序 `filter_on_miss`（跳行查找）门控的 `miss_out` 补齐段级行集过滤。

use super::hybrid::FrameSync;
use super::lookup::{typed_case, MissOut, ResolvedLookup};
use super::{shape, BindSrc, VarName, SD_HCUR_TABLE};

/// 统一装配混合计划的段级 `Frame` 同步与 `miss_out` 段模板/绑定；
/// 非混合计划清空 `miss_out.seg_sql` 并返回空列表。
pub(super) fn prepare(
    hybrid_on: bool,
    projections: &[ResolvedLookup],
    miss_outs: &mut [MissOut],
    plan_binds: &[(String, BindSrc)],
) -> Vec<FrameSync> {
    if !hybrid_on {
        for m in miss_outs {
            m.seg_sql = None;
        }
        return Vec::new();
    }
    apply_skip_gates_to_miss_outs(projections, miss_outs);
    for m in miss_outs {
        if let Some(seg) = &m.seg_sql {
            m.binds = collect_used_binds(seg, plan_binds, &m.binds);
        }
    }
    build_frame_syncs(projections, plan_binds)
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

/// 若存在位于 `miss_out` 之前的 `filter_on_miss` 查找，为该 `miss_out` 的
/// `seg_sql` 注入前序跳行门控，避免被前序跳行过滤的行错误触发 miss 回填。
fn apply_skip_gates_to_miss_outs(projections: &[ResolvedLookup], miss_outs: &mut [MissOut]) {
    let mut prior_skips: Vec<&ResolvedLookup> = Vec::new();
    for l in projections {
        if let Some(lmo) = &l.render.miss_out {
            if !prior_skips.is_empty() {
                if let Some(mo) = miss_outs.iter_mut().find(|m| m.pc == lmo.pc) {
                    if let Some(seg) = &mut mo.seg_sql {
                        let filtered = filtered_hcur_subquery(&prior_skips, projections);
                        *seg =
                            seg.replacen(&format!("SELECT * FROM {SD_HCUR_TABLE}"), &filtered, 1);
                    }
                }
            }
        }
        if l.filter_on_miss {
            prior_skips.push(l);
        }
    }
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

fn filtered_hcur_subquery(skips: &[&ResolvedLookup], all: &[ResolvedLookup]) -> String {
    let mut ctes = Vec::new();
    let mut joins = Vec::new();
    let mut preds = Vec::with_capacity(skips.len());
    for s in skips {
        register_lookup(s, all, &mut ctes, &mut joins);
        preds.push(format!("({})", s.render.hit));
    }
    let with = std::iter::once(format!("sd_cur AS (SELECT * FROM {SD_HCUR_TABLE})"))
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
