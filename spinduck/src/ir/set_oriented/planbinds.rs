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
/// 未被引用的形参不携带（避免对未用形参做帧解析）。与 `used_binds` 共享
/// 同一词法口径（`sql_tokens` / `has_token`）——裸子串匹配会把字符串 /
/// 美元引号字面量、注释与含 `$` 标识符（`a$v_x`）内的占位符文本误判为引用。
pub(super) fn param_binds(
    copy: &CopyLoop<'_>,
    generated: &copy::CopySql,
) -> Vec<(String, BindSrc)> {
    let sql_words = sql_tokens(&generated.sql);
    let guard_words: Vec<Vec<String>> = generated
        .expr_guards
        .iter()
        .map(|g| sql_tokens(g))
        .collect();
    param_binds_in(copy.binds, &copy.in_params, &sql_words, &guard_words)
}

/// §4.2 核心（纯函数）：`binds` 中身为 IN 形参变量、且被批写 SQL 或任一
/// 行级守卫以完整 token 引用的占位符，保持 `binds` 原序。
fn param_binds_in(
    binds: &[(String, BindSrc)],
    in_params: &std::collections::BTreeSet<String>,
    sql_words: &[String],
    guard_words: &[Vec<String>],
) -> Vec<(String, BindSrc)> {
    let referenced =
        |ph: &str| has_token(sql_words, ph) || guard_words.iter().any(|words| has_token(words, ph));
    binds
        .iter()
        .filter(|(ph, src)| {
            matches!(src, BindSrc::Var(v) if in_params.contains(&v.0.to_ascii_lowercase()))
                && referenced(ph)
        })
        .cloned()
        .collect()
}

/// 按 SQL 实际引用过滤绑定集：只保留在该 SQL **结构位置**以**完整 token**
/// 出现的占位符（`$v_p_i_f` 与 `$v_p_i_flag` 是两个 token；字面量
/// `'$v_p_i_unused'` 不算引用）。保持 `binds` 原序并按占位符名去重（先
/// 出现者胜）。
///
/// `duckdb-rs` 同时拒绝缺失与多余命名参数，而 `plan.binds` 是批写/物化/
/// 守卫/出口各条 SQL 占位符的并集：每条 SQL 下发前只传自身引用的绑定。
/// 过滤只会剔除未被引用的多余项——SQL 引用了而绑定集缺失的占位符原样
/// 暴露给内核（不吞错）。
pub(crate) fn used_binds<'a>(
    sql: &str,
    binds: impl IntoIterator<Item = &'a (String, BindSrc)>,
) -> Vec<(String, BindSrc)> {
    let words = sql_tokens(sql);
    let mut used: Vec<(String, BindSrc)> = Vec::new();
    for (ph, src) in binds {
        if has_token(&words, ph) && !used.iter().any(|(p, _)| p == ph) {
            used.push((ph.clone(), src.clone()));
        }
    }
    used
}

/// SQL 词法 token 列表（非引号 token 小写归一）。主路径委托
/// `shape::Tokens::new`——与 `entry::bind_guards` / `generate::fill_binds` /
/// `copy::fn_distincts` / `route::reject_frame_binds` 共享
/// `ogsql_parser::Tokenizer` 单一词法真源：原生识别 `'…'` / `"…"` /
/// `$$…$$` / `$tag$…$tag$`、`-- …` 行注释与嵌套 `/* … */` 块注释、含 `$`
/// 的完整标识符（`a$v_x` 是一个 token）。仅当分词失败（返回 `None`，如
/// 未闭合引号）时回退到字节扫描器，保持「无失败路径」属性。
fn sql_tokens(sql: &str) -> Vec<String> {
    match super::shape::Tokens::new(sql) {
        Some(tokens) => tokens.words().to_vec(),
        None => fallback_tokens(sql),
    }
}

/// 占位符 `ph` 是否以完整 token 出现于 `words`。
fn has_token(words: &[String], ph: &str) -> bool {
    words.iter().any(|w| w == ph)
}

/// 回退路径（`shape::Tokens::new` 返回 `None`）的占位符 token 收集：只
/// 产出结构位置的 `$<ident>` 完整 token 并小写归一（与主路径一致）。
fn fallback_tokens(sql: &str) -> Vec<String> {
    let mut found = Vec::new();
    scan_param_tokens(sql, |tok| {
        let tok = tok.to_ascii_lowercase();
        if !found.contains(&tok) {
            found.push(tok);
        }
    });
    found
}

/// 单遍扫描 `sql`，对每个结构位置的 `$<ident>` 完整 token 调用 `visit`。
/// 跳过 `'…'` / `"…"` 引号段、`-- …\n` 行注释与**嵌套** `/* … */` 块
/// 注释、`$$…$$` 与 `$tag$…$tag$` 美元引号字面量；完整消费含 `$` 的
/// 标识符并要求 `$` 具前导标识符边界（`i == 0 || !is_ident(b[i - 1])`），
/// 使 `a$v_p_i_gate` 不产生 `$v_p_i_gate` token。token 只含 ASCII
/// `[A-Za-z0-9_]`，切片必落在 UTF-8 字符边界上。
fn scan_param_tokens<'s>(sql: &'s str, mut visit: impl FnMut(&'s str)) {
    let b = sql.as_bytes();
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let is_ident_start = |c: u8| c.is_ascii_alphabetic() || c == b'_' || c >= 0x80;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' => i = skip_quoted(b, i),
            b'-' if b.get(i + 1) == Some(&b'-') => i = skip_line_comment(b, i),
            b'/' if b.get(i + 1) == Some(&b'*') => i = skip_block_comment(b, i),
            b'$' if i == 0 || !is_ident(b[i - 1]) => {
                if let Some(end) = skip_dollar_quoted(b, i) {
                    i = end;
                } else {
                    let start = i + 1;
                    let mut end = start;
                    while end < b.len() && is_ident(b[end]) {
                        end += 1;
                    }
                    if end > start {
                        visit(&sql[i..end]);
                    }
                    i = end.max(start);
                }
            }
            c if is_ident_start(c) => {
                i += 1;
                while i < b.len() && (is_ident(b[i]) || b[i] == b'$' || b[i] >= 0x80) {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
}

/// 跳过 `b[i]` 处起始的引号段（`'…'` 字面量或 `"…"` 标识符；成对的同
/// 引号为段内转义），返回段末之后的下标；未闭合时到串尾。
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

/// 跳过 `b[i]` 处起始的 `--` 行注释（到换行符之后或串尾）。
fn skip_line_comment(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i] != b'\n' {
        i += 1;
    }
    if i < b.len() {
        i += 1;
    }
    i
}

/// 跳过 `b[i]` 处起始的 `/* … */` 块注释（支持嵌套），返回块末之后的下标；
/// 未闭合时到串尾。
fn skip_block_comment(b: &[u8], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < b.len() {
        if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
        } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
            depth = depth.saturating_sub(1);
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    i
}

/// 若 `b[i]` 起始 `$$…$$` / `$tag$…$tag$` 美元引号字面量，返回其末尾之后
/// 的下标（未闭合时到串尾）；否则 `None`（交调用方按 `$<ident>` 处理）。
fn skip_dollar_quoted(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] >= 0x80) {
        j += 1;
    }
    if b.get(j) != Some(&b'$') {
        return None;
    }
    let delim = &b[i..=j];
    let mut k = j + 1;
    while k + delim.len() <= b.len() {
        if &b[k..k + delim.len()] == delim {
            return Some(k + delim.len());
        }
        k += 1;
    }
    Some(b.len())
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
    use std::collections::BTreeSet;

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

    /// 同一 SQL 分别经两条路径过滤并断言结果一致且等于期望：主路径
    /// （`shape::Tokens::new` 分词成功）与回退字节扫描（分词失败）。回退以
    /// 「换行 + 未闭合单引号」强制触发——追加文本不含占位符，期望集不变。
    fn assert_both_paths(sql: &str, all: &[&str], expected: &[&str]) {
        let all = binds(all);
        assert!(
            crate::ir::set_oriented::shape::Tokens::new(sql).is_some(),
            "主路径前提：分词须成功: {sql}"
        );
        let forced = format!("{sql}\n'");
        assert!(
            crate::ir::set_oriented::shape::Tokens::new(&forced).is_none(),
            "回退前提：分词须失败: {forced}"
        );
        assert_eq!(names(&used_binds(sql, &all)), expected, "主路径: {sql}");
        assert_eq!(names(&used_binds(&forced, &all)), expected, "回退: {sql}");
    }

    /// C1（F1）：`$$…$$` / `$tag$…$tag$` 美元引号字面量内的单引号不是字面量
    /// 起点，其后结构位置的占位符不得被吞掉。
    #[test]
    fn should_keep_placeholders_after_dollar_quoted_apostrophe() {
        assert_both_paths(
            "SELECT $$ don't $$ AS tag, $v_a FROM t WHERE tag = $v_b",
            &["$v_a", "$v_b"],
            &["$v_a", "$v_b"],
        );
        assert_both_paths(
            "SELECT $q$ don't $q$ AS tag, $v_a FROM t WHERE tag = $v_b",
            &["$v_a", "$v_b"],
            &["$v_a", "$v_b"],
        );
    }

    /// C2（F1）：美元引号字面量体内的 `$v_…` 文本不是引用（含以占位符名
    /// 为标签的 `$v_gate$…$v_gate$`）。
    #[test]
    fn should_not_bind_placeholder_text_inside_dollar_quoted_literal() {
        assert_both_paths(
            "SELECT $$ $v_gate $$ AS tag FROM t WHERE tag = $v_filter",
            &["$v_filter", "$v_gate"],
            &["$v_filter"],
        );
        assert_both_paths(
            "SELECT $v_gate$hello$v_gate$ AS tag FROM t WHERE tag = $v_filter",
            &["$v_filter", "$v_gate"],
            &["$v_filter"],
        );
    }

    /// C3（F1）：`$` 的前导标识符边界——`a$v_gate` 是单个标识符，不产生
    /// `$v_gate` token。
    #[test]
    fn should_not_bind_placeholder_suffix_of_dollar_identifier() {
        assert_both_paths(
            "SELECT a$v_gate AS tag FROM t WHERE tag = $v_filter",
            &["$v_filter", "$v_gate"],
            &["$v_filter"],
        );
    }

    /// C4（F1）：`-- …\n` 行注释（含注释内单引号）与嵌套 `/* … */` 块注释
    /// 内的 `$v_…` 文本不是引用，注释后的占位符照常识别。
    #[test]
    fn should_skip_line_and_nested_block_comments_when_matching_placeholders() {
        assert_both_paths(
            "SELECT $v_a -- don't $v_b\n, /* $v_c /* nested $v_d */ $v_e */ $v_f",
            &["$v_a", "$v_b", "$v_c", "$v_d", "$v_e", "$v_f"],
            &["$v_a", "$v_f"],
        );
    }

    /// nit-1：`param_binds` 与 `used_binds` 同一词法口径——批写 SQL 的美元
    /// 引号字面量、含 `$` 标识符与注释内的占位符文本不并入绑定集；行级
    /// 守卫结构位置的引用并入；非 IN 形参的变量绑定不并入；保持原序。
    #[test]
    fn should_merge_only_param_placeholders_referenced_as_whole_tokens() {
        let all = binds(&["$v_p_i_filter", "$v_p_i_gate", "$v_p_i_tag", "$v_l_x"]);
        let in_params: BTreeSet<String> = ["filter", "gate", "tag"]
            .iter()
            .map(|p| format!("p_i_{p}"))
            .collect();
        let sql_words = sql_tokens(
            "INSERT INTO t SELECT $$ $v_p_i_gate $$, a$v_p_i_tag FROM h \
             WHERE x = $v_p_i_filter -- $v_p_i_tag\n",
        );
        let guards = [sql_tokens(
            "SELECT 1 WHERE y = $v_p_i_gate /* $v_p_i_tag */",
        )];
        assert_eq!(
            names(&param_binds_in(&all, &in_params, &sql_words, &guards)),
            ["$v_p_i_filter", "$v_p_i_gate"],
            "批写 SQL 结构位置引用 + 守卫引用；字面量 / 含 `$` 标识符 / 注释内不算"
        );
        let no_guards: [Vec<String>; 0] = [];
        assert_eq!(
            names(&param_binds_in(&all, &in_params, &sql_words, &no_guards)),
            ["$v_p_i_filter"],
            "无守卫时只剩批写 SQL 的结构位置引用"
        );
        let sql_x = sql_tokens("SELECT $v_l_x, $v_p_i_tag FROM h");
        assert_eq!(
            names(&param_binds_in(&all, &in_params, &sql_x, &no_guards)),
            ["$v_p_i_tag"],
            "非 IN 形参的变量绑定（`$v_l_x`）不并入"
        );
    }
}
