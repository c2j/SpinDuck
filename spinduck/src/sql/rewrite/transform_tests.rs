//! 解析级变换与规则重命名单测（自 `rewrite.rs` 拆分，AGENTS §3；断言一字不改）。

use crate::sql::rewrite::{
    apply_ast_transforms, oracle_format_to_strftime, rewrite_tokens, rewrite_tokens_with_rules,
};

#[test]
fn should_requote_embedded_format_mask() {
    // 回归守护：掩码内含单引号字面量时，unquote 后必须 requote 再嵌入，
    // 否则产出畸形 SQL（''y' 曾还原为 'y' 直接进入 strftime 字面量）
    // 掩码 x'y 经大写化后字面量 ' 必须以 '' 转义嵌入（requote），
    // 否则 'X'Y' 会让字符串提前闭合（畸形 SQL）
    assert_eq!(
        apply_ast_transforms("to_char(d, 'x''y')").unwrap(),
        "strftime(d, 'X''Y')"
    );
}

#[test]
fn should_not_panic_on_unterminated_string() {
    // 未闭合字符串吞掉右括号：不得越界 panic，原样返回交由下游报错
    let out = apply_ast_transforms("to_char(d, 'x''y'yyyymmdd')").unwrap();
    assert_eq!(out, "to_char(d, 'x''y'yyyymmdd')");
}

#[test]
fn should_transform_decode_to_case_with_default() {
    let r = apply_ast_transforms("SELECT decode(t.bs, '1', 'B', '-1', 'S', '0') FROM t").unwrap();
    assert!(
        r.contains("CASE t.bs WHEN '1' THEN 'B' WHEN '-1' THEN 'S' ELSE '0' END"),
        "{r}"
    );
}

#[test]
fn should_preserve_multibyte_literals_in_decode_arguments() {
    // 中文实参经顶层逗号切分后必须逐字保留（UTF-8 不得按字节当字符处理）
    let r =
        apply_ast_transforms("SELECT decode(t.bs, '1', '甲', '2', '乙', '其他') FROM t").unwrap();
    assert!(
        r.contains("WHEN '1' THEN '甲'") && r.contains("ELSE '其他' END"),
        "{r}"
    );
}

#[test]
fn should_transform_nested_decode_innermost_first() {
    let r =
        apply_ast_transforms("SELECT decode(m, '001', decode(v, '0', 0, f), f) FROM t").unwrap();
    assert_eq!(r.matches("CASE").count(), 2, "{r}");
    assert!(!r.to_uppercase().contains("DECODE("), "{r}");
}

#[test]
fn should_not_touch_function_like_text_inside_string_literals() {
    // 字符串里的 to_char(...) 不是函数调用，必须原样保留
    let sql = "SELECT 'to_char(x, ''YYYY'')' AS s FROM t";
    let r = apply_ast_transforms(sql).unwrap();
    assert_eq!(r, sql, "{r}");
}

#[test]
fn should_transform_every_occurrence_in_one_statement() {
    let r = apply_ast_transforms("SELECT to_number(a), to_number(b) FROM t").unwrap();
    assert_eq!(r.matches("CAST(").count(), 2, "{r}");
    assert!(!r.to_ascii_uppercase().contains("TO_NUMBER("), "{r}");
}

#[test]
fn should_keep_commas_inside_literal_arguments() {
    // 字面量里的逗号不能当作参数分隔符
    let r = apply_ast_transforms("SELECT decode(k, ',', 'x', 'y') FROM t").unwrap();
    assert!(r.contains("WHEN ',' THEN 'x'"), "{r}");
    assert!(r.contains("ELSE 'y'"), "{r}");
}

#[test]
fn should_transform_to_number_to_cast() {
    let r = apply_ast_transforms("SELECT to_number(t.bs) * 2 FROM t").unwrap();
    assert!(r.contains("CAST(t.bs AS DECIMAL(38,6))"), "{r}");
}

#[test]
fn should_transform_to_char_with_oracle_format() {
    let r = apply_ast_transforms("SELECT to_char(now(), 'YYYYMMDD') FROM t").unwrap();
    assert!(r.contains("strftime(now(), '%Y%m%d')"), "{r}");
}

#[test]
fn should_transform_intertonum_with_wrapped_paren_expr() {
    // Bin 渲染带外层括号：intertonum((strptime(..) - strptime(..))) 也要可拆
    let r = apply_ast_transforms(
        "SELECT intervaltonum((strptime('20240110', '%Y%m%d') - strptime('20240101', '%Y%m%d'))) FROM sys_dummy",
    )
    .unwrap();
    assert!(
        r.contains(
            "date_diff('day', strptime('20240101', '%Y%m%d'), strptime('20240110', '%Y%m%d'))"
        ),
        "{r}"
    );
}

#[test]
fn should_transform_to_date_to_strptime() {
    let r = apply_ast_transforms("SELECT to_date(d, 'YYYYMMDD') FROM t").unwrap();
    assert_eq!(r, "SELECT strptime(d, '%Y%m%d') FROM t");
}

#[test]
fn should_transform_intertonum_to_date_diff() {
    // 语料 FNC_GET_PURCHASE_JS_DAYS：A - B → date_diff('day', B, A)
    let r = apply_ast_transforms(
        "SELECT intervaltonum(to_date('20240110', 'YYYYMMDD') - to_date('20240101', 'YYYYMMDD')) FROM sys_dummy",
    )
    .unwrap();
    // 内层 to_date 先行变换，intertonum 收到的操作数已是 strptime 形态
    assert_eq!(
        r,
        "SELECT date_diff('day', strptime('20240101', '%Y%m%d'), strptime('20240110', '%Y%m%d')) FROM sys_dummy",
        "{r}"
    );
}

#[test]
fn should_transform_to_char_of_to_date_with_interval() {
    let r =
        apply_ast_transforms("SELECT to_char(to_date(d, 'YYYYMMDD') + v_days, 'YYYYMMDD') FROM t")
            .unwrap();
    assert!(
        r.contains("strftime(strptime(d, '%Y%m%d') + v_days, '%Y%m%d')"),
        "{r}"
    );
}

#[test]
fn should_rename_simple_functions_via_token_pass() {
    let u = rewrite_tokens_with_rules(
        "SELECT nvl(a, sysdate), substr(b, 1, 2) FROM t WHERE x = p_i_date",
        &["p_i_date".to_string()].into_iter().collect(),
        &[
            ("NVL", "COALESCE"),
            ("SYSDATE", "CURRENT_TIMESTAMP"),
            ("SUBSTR", "SUBSTRING"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect(),
    )
    .unwrap();
    assert!(
        u.text.contains("COALESCE(a, CURRENT_TIMESTAMP)"),
        "{}",
        u.text
    );
    assert!(u.text.contains("SUBSTRING(b, 1, 2)"), "{}", u.text);
    assert!(u.text.contains("$v_p_i_date"), "{}", u.text);
}

#[test]
fn should_convert_oracle_format_tokens() {
    assert_eq!(oracle_format_to_strftime("YYYYMMDD"), "%Y%m%d");
    assert_eq!(
        oracle_format_to_strftime("YYYYMMDDHH24MISS"),
        "%Y%m%d%H%M%S"
    );
}

#[test]
fn should_reject_single_argument_mod_with_biz_0133() {
    // `mod(a)` 单实参：ast.rs MOD 变换要求 2 实参 → BIZ-0133 显式拒绝；
    // 与中缀 MOD 的 BIZ-0126（gate/dialect.rs 词元扫描）分属不同拒绝点
    let err = apply_ast_transforms("SELECT mod(v) INTO x FROM t").unwrap_err();
    assert_eq!(err.code.0, "BIZ-0133", "{}", err.message);
}

#[test]
fn should_switch_query_term_for_values_branch_in_union() {
    // 九轮阻断：UNION 的 VALUES/TABLE 兄弟分支必须切换查询项——
    // `… FROM supplier s UNION ALL VALUES(s) LIMIT s` 的 VALUES 分支
    // 不继承左支 SELECT 别名 s，PL 标量 s 正常绑定为 $v_s
    // （旧实现 VALUES(s) 原样保留 → 运行期 KERNEL-0010）。
    let u = rewrite_tokens(
        "SELECT s_suppkey FROM supplier s UNION ALL VALUES(s) LIMIT s",
        &["s".to_string()].into_iter().collect(),
    )
    .unwrap();
    assert!(u.text.contains("VALUES($v_s)"), "{}", u.text);
    assert!(u.text.contains("LIMIT $v_s"), "{}", u.text);
}

#[test]
fn should_open_query_frame_for_parenthesized_values_branch() {
    // 十轮阻断：括号包裹的 VALUES/TABLE 兄弟分支必须开查询帧——
    // `… UNION ALL (VALUES(s))` 的 VALUES 词元须处于查询域，
    // 消费兄弟待决切换查询项，PL 标量 s 正常绑定 $v_s
    // （旧实现 lparen_opens_query 只认 SELECT/WITH，VALUES(s)
    //  被左支别名 s 遮蔽未替换 → 运行期 KERNEL-0010）。
    let u = rewrite_tokens(
        "SELECT s_suppkey FROM supplier s UNION ALL (VALUES(s)) LIMIT s",
        &["s".to_string()].into_iter().collect(),
    )
    .unwrap();
    assert!(u.text.contains("VALUES($v_s)"), "{}", u.text);
    assert!(u.text.contains("LIMIT $v_s"), "{}", u.text);
}

#[test]
fn should_keep_set_output_alias_in_union_order_by() {
    // 十轮阻断：集合操作输出别名作用域——首支 `AS s` 是集合结果
    // 列名：集合尾 ORDER BY 可见（保留 s），兄弟分支与 LIMIT
    // 表达式域不可见（s 绑 PL 标量 $v_s——LIMIT 不接受列引用）。
    let u = rewrite_tokens(
        "SELECT 5 AS s UNION ALL SELECT s FROM sys_dummy ORDER BY s LIMIT s",
        &["s".to_string()].into_iter().collect(),
    )
    .unwrap();
    assert!(u.text.contains("ORDER BY s LIMIT $v_s"), "{}", u.text);
    assert!(u.text.contains("SELECT $v_s FROM sys_dummy"), "{}", u.text);
}

#[test]
fn should_switch_query_term_for_table_branch_in_union() {
    // TABLE 兄弟分支同口径：`UNION ALL TABLE t2` 切换查询项后，
    // 左支别名对分支后续词元不可见（ORDER BY 不终止查询项，别名
    // 可见性差异在此暴露；LIMIT/OFFSET/FETCH 会 end_term 使两态
    // 一致，不适合做判别位）。
    let u = rewrite_tokens(
        "SELECT a FROM t1 x UNION ALL TABLE t2 ORDER BY x",
        &["x".to_string()].into_iter().collect(),
    )
    .unwrap();
    assert!(u.text.contains("ORDER BY $v_x"), "{}", u.text);
}

#[test]
fn should_keep_set_output_alias_for_parenthesized_first_branch() {
    // 十一轮阻断 1：括号首支的集合输出别名——`((SELECT 5 AS s) UNION ALL
    // SELECT 6 …)` 的首支查询项在 `)` 回卷时弹出、UNION 才成立；输出
    // 别名 s 须经该成员 qid 提升，集合尾 ORDER BY s 保留列引用、
    // LIMIT s 绑 PL 标量（旧实现 ORDER BY 被改写成 $v_s）。
    let u = rewrite_tokens(
        "((SELECT 5 AS s) UNION ALL SELECT 6 ORDER BY s LIMIT s)",
        &["s".to_string()].into_iter().collect(),
    )
    .unwrap();
    assert!(u.text.contains("ORDER BY s LIMIT $v_s"), "{}", u.text);
}

#[test]
fn should_bind_pl_scalar_for_select_expr_same_as_output_alias() {
    // 十一轮阻断 2：首支表达式与输出别名同名——`SELECT s AS s` 的表达式
    // s 在集合成立前不是输出别名（成员分支体内不可见），须绑 PL 标量；
    // `AS s` 仍是别名定义位（旧实现表达式 s 被过早保护原样保留）。
    let u = rewrite_tokens(
        "SELECT s AS s UNION ALL SELECT 1 ORDER BY s LIMIT s",
        &["s".to_string()].into_iter().collect(),
    )
    .unwrap();
    assert!(u.text.contains("SELECT $v_s AS s"), "{}", u.text);
    assert!(u.text.contains("ORDER BY s LIMIT $v_s"), "{}", u.text);
}

#[test]
fn should_keep_table_relation_name_in_parenthesized_table_branch() {
    // 十一轮阻断 3：括号 `TABLE` 的关系名——`TABLE x` 的 x 是表名位置
    // （≡ SELECT * FROM x），不得按 PL 变量绑定（旧实现产出
    // `(TABLE $v_x)` → parser syntax error）。
    let u = rewrite_tokens(
        "SELECT 1 AS x UNION ALL (TABLE x) ORDER BY x",
        &["x".to_string()].into_iter().collect(),
    )
    .unwrap();
    assert!(u.text.contains("(TABLE x)"), "{}", u.text);
    assert!(u.text.contains("ORDER BY x"), "{}", u.text);
}
