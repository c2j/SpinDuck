//! 转换计划绑定集装配：批写/守卫 SQL 实际引用的占位符 → BindSrc（设计 v3.1 §4.2）。

use super::{copy, resolve, route, BindSrc, CopyLoop, SkipReason};

pub(super) fn route_guards(
    copy: &CopyLoop<'_>,
    resolved: &resolve::HoistedLookups,
) -> Result<Vec<String>, SkipReason> {
    let mut guards = Vec::new();
    if let Some((v, lit)) = &copy.route {
        let Some((l, _)) = resolved.iter().find(|(l, _)| &l.var == v) else {
            return Err(SkipReason::UnsupportedControlFlow);
        };
        guards.push(route::guard(l, lit)?);
    }
    Ok(guards)
}

/// §4.2：把批写 SQL/守卫实际引用的 IN 形参占位符并入绑定集（去重）。
pub(super) fn with_param_binds(
    copy: &CopyLoop<'_>,
    generated: &copy::CopySql,
    mut binds: Vec<(String, BindSrc)>,
) -> Vec<(String, BindSrc)> {
    for (ph, src) in param_binds(copy, generated) {
        if !binds.iter().any(|(p, _)| p == &ph) {
            binds.push((ph, src));
        }
    }
    binds
}

/// §4.2：批写 SQL 与行级守卫中实际引用的 IN 形参占位符，运行期按名绑定；
/// 未被引用的形参不携带（避免对未用形参做帧解析）。
pub(super) fn param_binds(
    copy: &CopyLoop<'_>,
    generated: &copy::CopySql,
) -> Vec<(String, BindSrc)> {
    copy.binds
        .iter()
        .filter(|(ph, src)| {
            matches!(src, BindSrc::Var(v) if copy.in_params.contains(&v.0.to_ascii_lowercase()))
                && (generated.sql.contains(ph.as_str())
                    || generated
                        .expr_guards
                        .iter()
                        .any(|g| g.contains(ph.as_str())))
        })
        .cloned()
        .collect()
}

/// 按 SQL 实际引用过滤绑定集（引号感知 + 完整 token 边界感知）：只保留在
/// 该 SQL **结构位置**——单引号字符串字面量（`''` 为字面量内转义）与双引号
/// 标识符之外——以**完整 token** 出现的占位符。`$v_<ident>` 之后不得紧跟
/// `[A-Za-z0-9_]`：`$v_p_i_f` 不匹配 `$v_p_i_flag`，字面量 `'$v_p_i_unused'`
/// 不算引用。保持 `binds` 原序并按占位符名去重（先出现者胜）。
///
/// `duckdb-rs` 同时拒绝缺失与多余命名参数，而 `plan.binds` 是批写/物化/
/// 守卫/出口各条 SQL 占位符的并集：每条 SQL 下发前只传自身引用的绑定。
/// 过滤只会剔除未被引用的多余项——SQL 引用了而绑定集缺失的占位符原样
/// 暴露给内核（不吞错）。
pub(crate) fn used_binds<'a>(
    sql: &str,
    binds: impl IntoIterator<Item = &'a (String, BindSrc)>,
) -> Vec<(String, BindSrc)> {
    let mut found: Vec<&str> = Vec::new();
    scan_param_tokens(sql, |tok| {
        if !found.contains(&tok) {
            found.push(tok);
        }
    });
    let mut used: Vec<(String, BindSrc)> = Vec::new();
    for (ph, src) in binds {
        if found.contains(&ph.as_str()) && !used.iter().any(|(p, _)| p == ph) {
            used.push((ph.clone(), src.clone()));
        }
    }
    used
}

/// 单遍扫描 `sql`，对每个结构位置的 `$<ident>` 完整 token（切片借用
/// `sql`；计划绑定名均为 `$v_…`）调用 `visit`。逐字节扫描：引号段按字节
/// 跳过，token 只含 ASCII `[A-Za-z0-9_]`，切片必落在 UTF-8 字符边界上。
fn scan_param_tokens<'s>(sql: &'s str, mut visit: impl FnMut(&'s str)) {
    let b = sql.as_bytes();
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' => i = skip_quoted(b, i),
            b'$' => {
                let start = i + 1;
                let mut end = start;
                while end < b.len() && is_ident(b[end]) {
                    end += 1;
                }
                let tok = i;
                i = end.max(start);
                if end > start {
                    visit(&sql[tok..end]);
                }
            }
            _ => i += 1,
        }
    }
}

/// 跳过 `b[i]` 处起始的引号段（`'…'` 字面量或 `"…"` 标识符；`q q` 为段内
/// 转义的 `q`），返回段末之后的下标；未闭合时到串尾。
fn skip_quoted(b: &[u8], mut i: usize) -> usize {
    let q = b[i];
    i += 1;
    while i < b.len() {
        if b[i] == q {
            if b.get(i + 1) == Some(&q) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    i
}

pub(super) fn query_binds(
    copy: &CopyLoop<'_>,
    resolved: &resolve::HoistedLookups,
) -> Vec<(String, BindSrc)> {
    let mut binds = query_binds_inner(copy, resolved);
    for (ph, src) in copy.aggs.iter().flat_map(|a| &a.static_binds) {
        if !binds.iter().any(|(p, _)| p == ph) {
            binds.push((ph.clone(), src.clone()));
        }
    }
    binds
}

fn query_binds_inner(
    copy: &CopyLoop<'_>,
    resolved: &resolve::HoistedLookups,
) -> Vec<(String, BindSrc)> {
    let mut binds = copy.query_binds.to_vec();
    for binds_src in copy
        .lookups
        .iter()
        .map(|l| &l.filter_binds)
        .chain(copy.tuples.iter().map(|t| &t.filter_binds))
        // 内联提升查找（__sd_lkN）的静态过滤绑定同样须随批写 SQL 解析；
        // 其占位符文本在派生表 WHERE 中，与过程级查找同口径去重。
        .chain(resolved.iter().map(|(l, _)| &l.filter_binds))
    {
        for (ph, src) in binds_src {
            // 查找结果已逐行代入投影，不能再从尚未 FETCH 的帧取值。
            if let BindSrc::Var(v) = src {
                if resolved.iter().any(|(l, _)| l.var == *v) {
                    continue;
                }
            }
            if !binds.iter().any(|(p, _)| p == ph) {
                binds.push((ph.clone(), src.clone()));
            }
        }
    }
    binds
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::VarName;

    /// 每个占位符名对应一个 `Var(<去前缀名>)` 绑定源。
    fn binds(names: &[&str]) -> Vec<(String, BindSrc)> {
        names
            .iter()
            .map(|n| {
                (
                    n.to_string(),
                    BindSrc::Var(VarName(n.trim_start_matches("$v_").into())),
                )
            })
            .collect()
    }

    fn names(used: &[(String, BindSrc)]) -> Vec<&str> {
        used.iter().map(|(p, _)| p.as_str()).collect()
    }

    /// 结构位置引用过滤：字符串字面量与双引号标识符内的同形文本不算引用。
    #[test]
    fn should_keep_only_placeholders_referenced_outside_quotes() {
        let all = binds(&["$v_a", "$v_b", "$v_c"]);
        let used = used_binds(
            "SELECT '$v_a', \"$v_a\" || $v_b FROM t WHERE c = $v_c",
            &all,
        );
        assert_eq!(names(&used), ["$v_b", "$v_c"]);
    }

    /// `''` 为字面量内转义：字面量在 `''` 处不结束，其后文本仍在字面量内；
    /// 真正闭合之后的占位符照常识别。
    #[test]
    fn should_treat_doubled_quote_as_escaped_quote_inside_literal() {
        let all = binds(&["$v_a", "$v_b"]);
        assert_eq!(
            names(&used_binds("SELECT 'it''s $v_a', $v_b", &all)),
            ["$v_b"]
        );
        assert_eq!(names(&used_binds("SELECT 'x''', $v_a", &all)), ["$v_a"]);
    }

    /// 前缀碰撞：`$v_p_i_f` 与 `$v_p_i_flag` 是两个完整 token，互不匹配。
    #[test]
    fn should_not_match_prefix_placeholders_across_token_boundary() {
        let all = binds(&["$v_p_i_f", "$v_p_i_flag"]);
        assert_eq!(
            names(&used_binds("WHERE x = $v_p_i_flag", &all)),
            ["$v_p_i_flag"]
        );
        assert_eq!(names(&used_binds("WHERE x = $v_p_i_f", &all)), ["$v_p_i_f"]);
        assert_eq!(
            names(&used_binds("WHERE x = $v_p_i_flag OR y = $v_p_i_f", &all)),
            ["$v_p_i_f", "$v_p_i_flag"],
            "保持绑定集原序，与 SQL 出现序无关"
        );
    }

    /// 空绑定集 / 无占位符 SQL → 空集；同名占位符去重取先出现者。
    #[test]
    fn should_return_empty_set_and_keep_first_occurrence() {
        assert!(used_binds("SELECT $v_a", &binds(&[])).is_empty());
        assert!(used_binds("SELECT 1", &binds(&["$v_a"])).is_empty());
        assert!(used_binds("", &binds(&["$v_a"])).is_empty());
        let dup = vec![
            ("$v_a".into(), BindSrc::Var(VarName("first".into()))),
            ("$v_b".into(), BindSrc::Var(VarName("b".into()))),
            ("$v_a".into(), BindSrc::Var(VarName("second".into()))),
        ];
        let used = used_binds("SELECT $v_b, $v_a", &dup);
        assert_eq!(names(&used), ["$v_a", "$v_b"]);
        assert_eq!(used[0].1, BindSrc::Var(VarName("first".into())));
    }

    /// 多字节 UTF-8 文本不 panic、其后的占位符可识别；非 `$v_` 的 `$` token
    /// （`$1`）不匹配 `$v_` 绑定；未闭合引号延续到串尾。
    #[test]
    fn should_scan_multibyte_text_and_ignore_non_bind_dollar_tokens() {
        let all = binds(&["$v_1", "$v_a"]);
        assert_eq!(
            names(&used_binds("SELECT '中文 $v_a', $1, $v_1", &all)),
            ["$v_1"]
        );
        assert!(used_binds("SELECT 'unterminated $v_a", &all).is_empty());
    }
}
