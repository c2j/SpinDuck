use super::*;

/// 单层绑定形态（fold 输出），测试期望复用同一拼装避免长串漂移。
fn bound(a: &str, b: &str) -> String {
    format!(
        "(SELECT CASE WHEN __sp_mod_b = 0 THEN __sp_mod_a \
         ELSE __sp_mod_a % __sp_mod_b END \
         FROM (SELECT {a} AS __sp_mod_a, {b} AS __sp_mod_b) AS __sp_mod_t)"
    )
}

#[test]
fn should_rewrite_infix_percent_zero_guard() {
    assert_eq!(
        rewrite_mod_zero("SELECT 7 % 0").unwrap(),
        format!("SELECT {}", bound("7", "0"))
    );
}

#[test]
fn should_rewrite_mod_call() {
    assert_eq!(
        rewrite_mod_zero("SELECT mod(7, 0)").unwrap(),
        format!("SELECT {}", bound("7", "0"))
    );
}

#[test]
fn should_keep_nonzero_cases_semantics() {
    // 非零除数：CASE 条件不命中 → ELSE 分支，值语义不变
    assert_eq!(
        rewrite_mod_zero("SELECT 7 % 3").unwrap(),
        format!("SELECT {}", bound("7", "3"))
    );
}

/// 运行期族分派单层绑定形态（十七轮①：非字面量/浮点可能除数）。
fn bound_rt(a: &str, b: &str) -> String {
    format!(
        "(SELECT CASE WHEN __sp_mod_b = 0 THEN __sp_mod_a \
         ELSE {} END \
         FROM (SELECT {a} AS __sp_mod_a, {b} AS __sp_mod_b) AS __sp_mod_t)",
        fold::runtime_dispatch_else("__sp_mod_a", "__sp_mod_b")
    )
}

#[test]
fn should_fold_chains_left_associative() {
    // ((a % b) % c)：内层先绑定，外层把内层整体作为左操作数再绑定一次；
    // b/c 为不可证族列 → 各层走运行期 typeof 分派（十七轮①）
    let inner = bound_rt("a", "b");
    let got = rewrite_mod_zero("SELECT a % b % c").unwrap();
    assert_eq!(got, format!("SELECT {}", bound_rt(&inner, "c")));
}

#[test]
fn should_rewrite_nested_mod_inside_call_args() {
    let got = rewrite_mod_zero("SELECT abs(mod(x, 0)) FROM t").unwrap();
    assert_eq!(got, format!("SELECT abs({}) FROM t", bound("x", "0")));
}

#[test]
fn should_not_touch_like_percent_in_string() {
    assert_eq!(
        rewrite_mod_zero("SELECT c FROM t WHERE n LIKE 'A%'").unwrap(),
        "SELECT c FROM t WHERE n LIKE 'A%'"
    );
}

#[test]
fn should_keep_text_without_mod_or_percent() {
    assert_eq!(rewrite_mod_zero("SELECT 1 + 2").unwrap(), "SELECT 1 + 2");
}

#[test]
fn should_keep_null_operand_propagation_shape() {
    // NULL 除数：CASE 条件非真 → ELSE 分支 NULL 传播（内核 % 对 NULL 得 NULL）
    assert_eq!(
        rewrite_mod_zero("SELECT 7 % NULL").unwrap(),
        format!("SELECT {}", bound("7", "NULL"))
    );
}

#[test]
fn should_treat_plus_after_operand_as_binary_not_unary() {
    // `1 + (a * b) % 1000`：% 比算术紧，折叠区是紧子表达式；二元 + 不得
    // 被当成一元前缀吞进左操作数（FR.q3 首跑实测）
    assert_eq!(
        rewrite_mod_zero("SELECT 1 + (a * b) % 1000 FROM t").unwrap(),
        format!("SELECT 1 + {} FROM t", bound("(a * b)", "1000"))
    );
}

#[test]
fn should_handle_nested_percent_group_in_arithmetic() {
    let got = rewrite_mod_zero("SELECT (1 + (a * 7) % 1000) % 5 = 1 FROM t").unwrap();
    assert!(
        got.contains(&format!("(1 + {})", bound("(a * 7)", "1000"))),
        "{got}"
    );
    assert!(got.contains("__sp_mod_b = 0"), "{got}");
}

#[test]
fn should_keep_long_chain_rewrite_linear() {
    // 三轮复审阻断 2：16 操作数旧实现 acc/b 双份复制 → 2^k 膨胀（89B→1.24MB）。
    // 操作数绑定形态每层只加常数包装，输出规模线性。
    let expr = (1..=16)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(" % ");
    let got = rewrite_mod_zero(&format!("SELECT {expr}")).unwrap();
    assert!(got.len() < 20_000, "len={}", got.len());
}

#[test]
fn should_keep_unary_minus_operand_in_chain() {
    // 行首/运算符后的 `-` 是一元：`-7 % 3` 的左操作数是 -7
    assert_eq!(
        rewrite_mod_zero("SELECT -7 % 3").unwrap(),
        format!("SELECT {}", bound("-7", "3"))
    );
}

// ── V61 三轮复审阻断：聚合/窗口/子查询操作数不得移入派生表 ──

#[test]
fn should_pass_through_aggregate_operand_with_nonzero_literal() {
    // COUNT(*) % 2：unsafe 操作数 + 非零字面量除数 → 内核原生 %
    // （b≠0 时 MOD 语义与原生 % 一致，且保住聚合上下文/基数）
    assert_eq!(
        rewrite_mod_zero("SELECT x, COUNT(*) % 2 FROM t GROUP BY x").unwrap(),
        "SELECT x, COUNT(*) % 2 FROM t GROUP BY x"
    );
}

#[test]
fn should_pass_through_mod_call_with_aggregate_and_literal() {
    // mod(count(*), 2) → count(*) % 2（产物不得含 mod(，防变换不收敛）
    assert_eq!(
        rewrite_mod_zero("SELECT mod(count(*), 2) FROM t").unwrap(),
        "SELECT count(*) % 2 FROM t"
    );
}

#[test]
fn should_reduce_aggregate_operand_with_zero_literal() {
    // COUNT(*) % 0 → MOD(n,0)=n 精确语义 = COUNT(*) 本身
    assert_eq!(
        rewrite_mod_zero("SELECT COUNT(*) % 0 FROM t").unwrap(),
        "SELECT COUNT(*) FROM t"
    );
}

#[test]
fn should_reject_aggregate_operand_with_variable_divisor() {
    // COUNT(*) % v：除数不可证非零 → 显式 BIZ-0136（不得静默走 NULL 口径）
    let err = rewrite_mod_zero("SELECT COUNT(*) % v FROM t").unwrap_err();
    assert_eq!(err.code.0, "BIZ-0136", "{}", err.message);
}

#[test]
fn should_reject_mod_call_with_aggregate_and_variable_divisor() {
    let err = rewrite_mod_zero("SELECT mod(count(*), v) FROM t").unwrap_err();
    assert_eq!(err.code.0, "BIZ-0136", "{}", err.message);
}

#[test]
fn should_pass_through_window_operand_with_literal() {
    // SUM(x) OVER () % 2：OVER → unsafe；字面量非零除数 → 原生 %
    assert_eq!(
        rewrite_mod_zero("SELECT SUM(x) OVER () % 2 FROM t").unwrap(),
        "SELECT SUM(x) OVER () % 2 FROM t"
    );
}

#[test]
fn should_reject_window_operand_with_variable_divisor() {
    let err = rewrite_mod_zero("SELECT SUM(x) OVER () % v FROM t").unwrap_err();
    assert_eq!(err.code.0, "BIZ-0136", "{}", err.message);
}

#[test]
fn should_reject_subquery_operand_with_variable_divisor() {
    // 标量子查询操作数同样不能进派生表（相关引用会脱离外层行）
    let err = rewrite_mod_zero("SELECT (SELECT max(y) FROM t2) % v FROM t").unwrap_err();
    assert_eq!(err.code.0, "BIZ-0136", "{}", err.message);
}

#[test]
fn should_keep_safe_operands_bound_form() {
    // 普通列/字面量/算术操作数不回退：仍走操作数绑定形态
    let got = rewrite_mod_zero("SELECT a + b % c * 2 FROM t").unwrap();
    assert!(got.contains("__sp_mod_a"), "{got}");
    assert!(got.contains("__sp_mod_b"), "{got}");
}

// ── 五轮复审阻断：窗口规约（OVER/FILTER/WITHIN GROUP 括号组）内的 %/mod() ──
// 规约内不能进派生表：字面量 0 内联折叠、非零/NULL 字面量原生保留、
// 变量/表达式除数显式 BIZ-0136。

#[test]
fn should_fold_percent_zero_inside_over_spec() {
    assert_eq!(
        rewrite_mod_zero("SELECT x, SUM(x) OVER (ORDER BY x % 0) FROM t").unwrap(),
        "SELECT x, SUM(x) OVER (ORDER BY x) FROM t"
    );
}

#[test]
fn should_keep_nonzero_literal_inside_over_spec() {
    // 非零字面量除数：内核原生 % 与 MOD 口径一致，原样保留
    assert_eq!(
        rewrite_mod_zero("SELECT SUM(x) OVER (ORDER BY x % 2) FROM t").unwrap(),
        "SELECT SUM(x) OVER (ORDER BY x % 2) FROM t"
    );
}

#[test]
fn should_reject_variable_divisor_inside_over_spec() {
    let err = rewrite_mod_zero("SELECT SUM(x) OVER (ORDER BY x % v) FROM t").unwrap_err();
    assert_eq!(err.code.0, "BIZ-0136", "{}", err.message);
}

#[test]
fn should_fold_mod_call_inside_over_spec() {
    assert_eq!(
        rewrite_mod_zero("SELECT SUM(x) OVER (ORDER BY mod(x, 0)) FROM t").unwrap(),
        "SELECT SUM(x) OVER (ORDER BY x) FROM t"
    );
    let err = rewrite_mod_zero("SELECT SUM(x) OVER (ORDER BY mod(x, v)) FROM t").unwrap_err();
    assert_eq!(err.code.0, "BIZ-0136", "{}", err.message);
}

#[test]
fn should_fold_percent_zero_inside_filter_spec() {
    // FILTER (WHERE …) 同属聚合后缀规约，口径一致
    assert_eq!(
        rewrite_mod_zero("SELECT SUM(x) FILTER (WHERE x % 0 > 1) FROM t").unwrap(),
        "SELECT SUM(x) FILTER (WHERE x > 1) FROM t"
    );
}

#[test]
fn should_not_bind_window_function_operand_itself() {
    // 四轮形态保持：窗口函数作 % 操作数 + 非零字面量 → 原生 %，不进派生表
    assert_eq!(
        rewrite_mod_zero("SELECT SUM(x) OVER () % 2 FROM t").unwrap(),
        "SELECT SUM(x) OVER () % 2 FROM t"
    );
}

// ── 六轮复审阻断：mod() 混合链 + Keyword 主元 ──

#[test]
fn should_chain_mod_call_as_left_operand_of_percent() {
    // `mod(x, 2) % 0`：mod() 是完整左操作数继续外层 % 链（旧实现命中
    // mod_call_span 后跳过闭括号，外层 % 漏改写 → 静默 NULL）。
    // % 0 返回被除数 = mod(x,2) 的绑定形态再被零模守卫包一层。
    let inner = bound("x", "2");
    assert_eq!(
        rewrite_mod_zero("SELECT mod(x, 2) % 0").unwrap(),
        format!("SELECT {}", bound(&inner, "0"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT mod(x, 2) % 3").unwrap(),
        format!("SELECT {}", bound(&inner, "3"))
    );
}

#[test]
fn should_apply_unsafe_split_to_mod_call_chain() {
    // 混合链位置 unsafe/字面量分流照常：聚合 mod 调用 + 变量除数 → BIZ-0136
    let err = rewrite_mod_zero("SELECT mod(count(*), 2) % v FROM t").unwrap_err();
    assert_eq!(err.code.0, "BIZ-0136", "{}", err.message);
    // 聚合 mod 调用 + 零字面量 → 退化为被除数（count(*) % 2 的内核形态）
    assert_eq!(
        rewrite_mod_zero("SELECT mod(count(*), 2) % 0 FROM t").unwrap(),
        "SELECT count(*) % 2 FROM t"
    );
}

#[test]
fn should_chain_mod_call_inside_over_spec() {
    // 规约内同口径：mod(x,2) % 0 → x % 2（%0 内联折叠被除数）
    assert_eq!(
        rewrite_mod_zero("SELECT SUM(x) OVER (ORDER BY mod(x, 2) % 0) FROM t").unwrap(),
        "SELECT SUM(x) OVER (ORDER BY x % 2) FROM t"
    );
    // 非零/NULL 字面量除数 → 原生 % 保留
    assert_eq!(
        rewrite_mod_zero("SELECT SUM(x) OVER (ORDER BY mod(x, 2) % 3) FROM t").unwrap(),
        "SELECT SUM(x) OVER (ORDER BY x % 2 % 3) FROM t"
    );
    assert_eq!(
        rewrite_mod_zero("SELECT SUM(x) OVER (ORDER BY mod(x, 2) % NULL) FROM t").unwrap(),
        "SELECT SUM(x) OVER (ORDER BY x % 2 % NULL) FROM t"
    );
    // 变量除数 → BIZ-0136
    let err = rewrite_mod_zero("SELECT SUM(x) OVER (ORDER BY mod(x, 2) % v) FROM t").unwrap_err();
    assert_eq!(err.code.0, "BIZ-0136", "{}", err.message);
}

#[test]
fn should_treat_keyword_call_as_complete_primary() {
    // COALESCE 是 Keyword 词元：Keyword+LParen 通用主元规则。旧枚举漏认 →
    // `(x, 0)` 被当 % 左操作数、实参括号组注入派生表 → 非法 SQL。
    assert_eq!(
        rewrite_mod_zero("SELECT coalesce(x, 0) % 0").unwrap(),
        format!("SELECT {}", bound("coalesce(x, 0)", "0"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT coalesce(x, 0) % 3").unwrap(),
        format!("SELECT {}", bound("coalesce(x, 0)", "3"))
    );
}

// ── 七轮复审阻断：typecast 后缀（::TYPE）与 +/- 一二元判定 ──

#[test]
fn should_include_typecast_suffix_in_mod_call_chain_operand() {
    // `mod(x, 2)::INTEGER % 0`：mod() 闭括号与 % 之间插 ::TYPE——用完整
    // 主元边界（typecast + postfix）判定 % 接续，mod() 含后缀作左操作数
    // （旧实现只看紧邻词元 → 外层 % 0 漏改写静默 NULL）。
    // 内层 mod 递归改写后 ::INTEGER 保留在操作数尾部。
    let inner = format!("{}::INTEGER", bound("x", "2"));
    assert_eq!(
        rewrite_mod_zero("SELECT mod(x, 2)::INTEGER % 0").unwrap(),
        format!("SELECT {}", bound(&inner, "0"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT mod(x, 2)::INTEGER % 3").unwrap(),
        format!("SELECT {}", bound(&inner, "3"))
    );
}

#[test]
fn should_chain_typecasted_primary_as_percent_operand() {
    // 普通主元的 ::TYPE 后缀本就在 primary_end 边界内——钉住不回退：
    // `x::int % 0`、`'7'::int % 0`、带精度 `x::decimal(10,2) % 0`。
    assert_eq!(
        rewrite_mod_zero("SELECT x::int % 0").unwrap(),
        format!("SELECT {}", bound("x::int", "0"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT '7'::int % 0").unwrap(),
        format!("SELECT {}", bound("'7'::int", "0"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT x::decimal(10,2) % 0").unwrap(),
        format!("SELECT {}", bound("x::decimal(10,2)", "0"))
    );
}

#[test]
fn should_classify_typecasted_zero_literal_divisor() {
    // 除数 `0::int`：literal_class 剥 ::TYPE 后缀 → Zero → % 0 守卫照常
    // （`x % 0::int` 的 0::int 求值即 0）。
    assert_eq!(
        rewrite_mod_zero("SELECT x % 0::int").unwrap(),
        format!("SELECT {}", bound("x", "0::int"))
    );
    // `2::int` 非零字面量 → 仍走绑定形态（NonZero 不在 unsafe 分流内）
    assert_eq!(
        rewrite_mod_zero("SELECT x % 2::int").unwrap(),
        format!("SELECT {}", bound("x", "2::int"))
    );
}

#[test]
fn should_treat_minus_after_typecast_operand_as_binary() {
    // `'10000'::INTEGER - 7 % 1000`：typecast 类型词 Keyword 是操作数
    // 结尾——二元 - 须跳过，% 链左操作数是 `7` 而非 `- (7)`。
    // 旧实现误判一元：primary_end 从 `-` 起吞 `(x*7)` 作左操作数，
    // 产物 `'10000'::INTEGER (SELECT …)` 缺运算符 → KERNEL-0010。
    assert_eq!(
        rewrite_mod_zero("SELECT '10000'::INTEGER - 7 % 1000").unwrap(),
        format!("SELECT '10000'::INTEGER - {}", bound("7", "1000"))
    );
    // expr::TYPE - expr 同口径
    assert_eq!(
        rewrite_mod_zero("SELECT x::int - y % 0").unwrap(),
        format!("SELECT x::int - {}", bound("y", "0"))
    );
}

#[test]
fn should_keep_unary_minus_after_operator_or_keyword_boundary() {
    // 一元 - 的前置词元（运算符/左括号/子句关键字序列）不得误判二元：
    // `a * -x % 0` 的 % 左操作数是 `-x`（一元整体）。
    // （WHERE/SELECT 等 Keyword 现在也算操作数结尾——见 can_end_operand
    // 口径：Keyword 可结尾 typecast 类型名/NULL/END；子句关键字后的
    // 一元 +/- 由值等价性兜底，见实现注释。）
    assert_eq!(
        rewrite_mod_zero("SELECT a * -x % 0").unwrap(),
        format!("SELECT a * {}", bound("-x", "0"))
    );
}

// ── 八轮复审阻断：cast 后零性 + 多词类型名 ──

#[test]
fn should_classify_integer_family_cast_by_rounded_value() {
    // 整数族 cast 四舍五入（向零远离，DuckDB/openGauss 同口径）：
    // `0.4::INTEGER` → 0 → Zero（参照 COUNT(*)%0.4::INTEGER=3 非 NULL）；
    // `0.5::INTEGER` → 1、`1.5::INTEGER` → 2、`-0.4::BIGINT` → 0。
    assert_eq!(literal_class("0.4::INTEGER"), LitClass::Zero);
    assert_eq!(literal_class("0.4::INT"), LitClass::Zero);
    assert_eq!(literal_class("-0.4::BIGINT"), LitClass::Zero);
    assert_eq!(literal_class("0.5::INTEGER"), LitClass::NonZero);
    assert_eq!(literal_class("1.5::INTEGER"), LitClass::NonZero);
    assert_eq!(literal_class("2::INT"), LitClass::NonZero);
}

#[test]
fn should_classify_decimal_cast_by_scale() {
    // DECIMAL/NUMERIC(p,s) 按 s 位小数舍入判零：0.04::decimal(10,1)=0.0
    // → Zero；0.05::decimal(10,1)=0.1 → NonZero；DECIMAL(p) 即 s=0。
    // 无 (p,s) 的裸 DECIMAL 内核口径不一（DuckDB=DECIMAL(18,3)、
    // openGauss=不受限 numeric）→ 无法证明 → Other。
    assert_eq!(literal_class("0.04::DECIMAL(10,1)"), LitClass::Zero);
    assert_eq!(literal_class("0.05::DECIMAL(10,1)"), LitClass::NonZero);
    assert_eq!(literal_class("0.4::DECIMAL(10)"), LitClass::Zero);
    assert_eq!(literal_class("0.4::DECIMAL"), LitClass::Other);
    assert_eq!(literal_class("0.4::NUMERIC(20,2)"), LitClass::NonZero);
}

#[test]
fn should_classify_float_family_cast_as_value_preserving() {
    // 浮点族 cast 保值：0.4::DOUBLE PRECISION=0.4 → NonZero；
    // `1::DOUBLE PRECISION` 多词类型名整体识别（八轮阻断 2 同口径）。
    assert_eq!(literal_class("0.4::DOUBLE PRECISION"), LitClass::NonZero);
    assert_eq!(literal_class("1::DOUBLE PRECISION"), LitClass::NonZero);
    assert_eq!(literal_class("0.0::FLOAT"), LitClass::Zero);
    // 下溢不可证（1e-50::REAL → 0.0）→ Other；非数值基底/未知类型 → Other
    assert_eq!(literal_class("1e-50::REAL"), LitClass::Other);
    assert_eq!(literal_class("x::int"), LitClass::Other);
    assert_eq!(literal_class("NULL::int"), LitClass::Null);
    assert_eq!(literal_class("0.4::VARCHAR"), LitClass::Other);
}

#[test]
fn should_reduce_aggregate_operand_with_casted_fractional_zero() {
    // COUNT(*) % 0.4::INTEGER：除数 cast 后为 0 → 退化为被除数
    // （参照 3；旧实现 literal_class 剥 cast 按 0.4 判 NonZero →
    // 原生 % → NULL）。
    assert_eq!(
        rewrite_mod_zero("SELECT COUNT(*) % 0.4::INTEGER FROM t").unwrap(),
        "SELECT COUNT(*) FROM t"
    );
    // 0.5::INTEGER cast 后为 1（非零）→ 原生 % 保留
    assert_eq!(
        rewrite_mod_zero("SELECT COUNT(*) % 0.5::INTEGER FROM t").unwrap(),
        "SELECT COUNT(*) % 0.5::INTEGER FROM t"
    );
}

#[test]
fn should_fold_casted_fractional_zero_inside_over_spec() {
    // 规约内同口径：`x % 0.4::INTEGER` → `x`（除数 cast 后为 0）
    assert_eq!(
        rewrite_mod_zero("SELECT SUM(x) OVER (ORDER BY x % 0.4::INTEGER) FROM t").unwrap(),
        "SELECT SUM(x) OVER (ORDER BY x) FROM t"
    );
}

#[test]
fn should_chain_multiword_typecast_as_percent_operand() {
    // `1::DOUBLE PRECISION % 0`：多词类型名（DOUBLE PRECISION）整体属
    // 主元——外层 % 0 成链（旧实现只消费一个类型词，PRECISION 留在
    // 边界外 → % 漏改写静默 NULL，参照 1）。
    // 十四轮③：`::<浮点族>` 字面量被除数同样经 rint int8 解析——
    // `1::DP % 0` → `1 % 0`（rint(1.0)=1；`1.5::DP % 0` → `2 % 0`，
    // 被除数侧 int8 语义对零除数同样生效，MOD(2,0)=2）。
    assert_eq!(
        rewrite_mod_zero("SELECT 1::DOUBLE PRECISION % 0").unwrap(),
        format!("SELECT {}", bound("1", "0"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT x::DOUBLE PRECISION % 0").unwrap(),
        format!("SELECT {}", bound("x::DOUBLE PRECISION", "0"))
    );
    // mod() 混合链同口径：`mod(x,2)::DOUBLE PRECISION % 0`
    let inner = format!("{}::DOUBLE PRECISION", bound("x", "2"));
    assert_eq!(
        rewrite_mod_zero("SELECT mod(x, 2)::DOUBLE PRECISION % 0").unwrap(),
        format!("SELECT {}", bound(&inner, "0"))
    );
}

// ── 九轮复审：typemod 合法性（非法参数组不得静默分类）──
// openGauss 实测：DECIMAL(0,0)/DECIMAL(1001,0)/DECIMAL(10,11)（p>1000、
// s>p）与 BIGINT(10)/DOUBLE PRECISION(10)（整型/浮点族不收 typemod）
// 全部报错。literal_class 对非法 typemod 必须 Other——unsafe/spec
// 分支据此 BIZ-0136 显式拒绝，不得把"cast 后值"分类套用到非法类型上
// （Zero 会让 unsafe 路径**丢弃除数文本**，掩盖内核本应报的类型错误）。

#[test]
fn should_classify_illegal_decimal_typemod_as_other() {
    assert_eq!(literal_class("0.4::DECIMAL(0,0)"), LitClass::Other);
    assert_eq!(literal_class("0.4::DECIMAL(1001,0)"), LitClass::Other);
    assert_eq!(literal_class("0.4::DECIMAL(10,11)"), LitClass::Other);
    assert_eq!(literal_class("0.4::DECIMAL(10,2,3)"), LitClass::Other);
    // 重复参数组（`T(p)(q)`）→ 毒化空 vec → Other（十一轮复审③）
    assert_eq!(literal_class("0.4::DECIMAL(3,1)(3,1)"), LitClass::Other);
    // 合法边界不受影响：DECIMAL(1,0)/(1000,1)/(10) 仍按 s 判零
    assert_eq!(literal_class("0.4::DECIMAL(1,0)"), LitClass::Zero);
    assert_eq!(literal_class("0.04::DECIMAL(1000,1)"), LitClass::Zero);
    // 十二轮矩阵⑦：合法小参数组同样按 s 舍入判零（0.04@scale1 → 0.0）
    assert_eq!(literal_class("0.04::DECIMAL(3,1)"), LitClass::Zero);
    assert_eq!(literal_class("0.04::DECIMAL(3, 1)"), LitClass::Zero);
    assert_eq!(literal_class("0.4::DECIMAL(10)"), LitClass::Zero);
}

#[test]
fn should_classify_illegal_nondecimal_typemod_as_other() {
    // 整数族/双精度不收 typemod：参数组出现即 Other（旧实现忽略参数
    // 直接按族分类 → `1::BIGINT(10)` 误判 NonZero、`0.4::DOUBLE
    // PRECISION(10)` 误判 NonZero）。
    assert_eq!(literal_class("1::BIGINT(10)"), LitClass::Other);
    assert_eq!(literal_class("0::INT(4)"), LitClass::Other);
    assert_eq!(literal_class("0.4::DOUBLE PRECISION(10)"), LitClass::Other);
    assert_eq!(literal_class("0.4::REAL(10)"), LitClass::Other);
    assert_eq!(literal_class("0.4::FLOAT8(3)"), LitClass::Other);
    // FLOAT(p) 合法（1..=53，p>24 为双精度语义）：保值判定按精度族
    assert_eq!(literal_class("0.4::FLOAT(10)"), LitClass::NonZero);
    assert_eq!(literal_class("1e-50::FLOAT(10)"), LitClass::Other);
    assert_eq!(literal_class("0.4::FLOAT(30)"), LitClass::NonZero);
    assert_eq!(literal_class("0.4::FLOAT(0)"), LitClass::Other);
    assert_eq!(literal_class("0.4::FLOAT(54)"), LitClass::Other);
}

#[test]
fn should_reject_aggregate_operand_with_illegal_typemod_divisor() {
    // unsafe + Other → BIZ-0136：非法 typemod 不得被 Zero/NonZero
    // 分类"救活"（Zero 会丢弃除数文本，掩盖内核类型错误）。
    for sql in [
        "SELECT COUNT(*) % 0.4::DECIMAL(0,0) FROM t",
        "SELECT COUNT(*) % 1::BIGINT(10) FROM t",
        "SELECT COUNT(*) % 0.4::DOUBLE PRECISION(10) FROM t",
        "SELECT COUNT(*) % 0.4::DECIMAL(3,1)(3,1) FROM t",
        "SELECT COUNT(*) % 0.4::DECIMAL(3, 1)(3, 1) INTO v FROM t",
    ] {
        let err = rewrite_mod_zero(sql).unwrap_err();
        assert_eq!(err.code.0, "BIZ-0136", "{sql} => {}", err.message);
    }
}

#[test]
fn should_reject_operand_with_illegal_typemod_even_on_safe_path() {
    // 十一轮复审：安全路径同样拒绝——非法 typemod 原样进绑定形态会被
    // DuckDB 静默接受（内核不校验多数 typemod），与 openGauss 语法错误
    // 分歧。operand_of 对全部操作数做 typemod 合法性总检 → BIZ-0136。
    for sql in [
        "SELECT x % 1::BIGINT(10)",
        "SELECT x % 1::INT(4)",
        "SELECT x % 1::DOUBLE PRECISION(10)",
        "SELECT x % 0.4::DECIMAL(3,1)(3,1)",
        "SELECT x % 0.4::DECIMAL(3, 1)(3, 1)",
        "SELECT 1::BIGINT(10) % x",
        "SELECT mod(x, 1::INT(4))",
        "SELECT 7 % 1::BIGINT(10) INTO v FROM t",
        "SELECT 7 % 1::DOUBLE PRECISION(10) INTO v FROM t",
    ] {
        let err = rewrite_mod_zero(sql).unwrap_err();
        assert_eq!(err.code.0, "BIZ-0136", "{sql} => {}", err.message);
    }
}

#[test]
fn should_keep_legal_typemod_operands_in_bound_form() {
    // 合法 typemod 不受总检影响：DECIMAL(10,2)/VARCHAR(10)/TIMESTAMP(3)
    // 等 openGauss 合法形态照常进绑定形态。
    for sql in [
        "SELECT x % 0.4::DECIMAL(10,2)",
        "SELECT x % '5'::VARCHAR(10)",
        "SELECT x % now()::TIMESTAMP(3)",
    ] {
        assert!(rewrite_mod_zero(sql).is_ok(), "{sql}");
    }
}

#[test]
fn should_consume_multiword_type_suffix_with_params() {
    // type_suffix_at 合成词元直测（不经 ogsql Parser——上游对
    // `::DOUBLE PRECISION(10)` 的 AST 形态另有验证）：多词名 +
    // 参数组整体消费，name/params/end 三件套钉住。
    use crate::sql::rewrite::concat::type_suffix_at;
    let toks = Tokenizer::new("::DOUBLE PRECISION(10)").tokenize().unwrap();
    let s = type_suffix_at("::DOUBLE PRECISION(10)", &toks, 1).unwrap();
    assert_eq!(s.name, "DOUBLE PRECISION");
    assert_eq!(s.params, Some(vec![10]));
    assert_eq!(s.end, toks.len() - 1); // Eof 前
    let toks = Tokenizer::new("::CHARACTER VARYING(20)")
        .tokenize()
        .unwrap();
    let s = type_suffix_at("::CHARACTER VARYING(20)", &toks, 1).unwrap();
    assert_eq!(s.name, "CHARACTER VARYING");
    assert_eq!(s.params, Some(vec![20]));
}

// ── 十四轮复审③：int % 浮点族 的 openGauss int8 解析 ──
// openGauss A 容器实测：`%` 在整数族与浮点族（REAL/DOUBLE PRECISION/
// FLOAT）操作数间按 int8%int8 解析——浮点侧 rint（IEEE 半数向偶）转
// int8，MOD(n,0)=n 保留。三族三值互异：int%DP / 数值% / mod()。
// 数值族（DECIMAL/NUMERIC/NUMBER）参与时仍走数值口径。

#[test]
fn should_plan_float_literal_rint_values() {
    use FloatLitPlan::*;
    assert_eq!(float_lit_plan("0.4::DOUBLE PRECISION"), Rint(0));
    assert_eq!(float_lit_plan("1.5::DOUBLE PRECISION"), Rint(2));
    assert_eq!(float_lit_plan("2.5::DOUBLE PRECISION"), Rint(2));
    assert_eq!(float_lit_plan("3.5::DOUBLE PRECISION"), Rint(4));
    assert_eq!(float_lit_plan("0.5::DOUBLE PRECISION"), Rint(0)); // ties→even
    assert_eq!(float_lit_plan("-2.5::DOUBLE PRECISION"), Rint(-2));
    assert_eq!(float_lit_plan("7 % 2"), NotFloat);
    assert_eq!(float_lit_plan("0.4::DECIMAL(3,1)"), NotFloat); // 数值族不走
    assert_eq!(float_lit_plan("0.4::REAL"), Rint(0));
    assert_eq!(float_lit_plan("x::DOUBLE PRECISION"), NotFloat); // 非字面量基底
                                                                 // 十五轮阻断：整体括号包裹的 cast 操作数同样走 int8 解析——
                                                                 // `(0.4::DP)` 与裸形态语义等价，旧实现尾词元 RParen 越出
                                                                 // suffix.end 判 NotFloat → 落内核 fmod（`3 % (0.4::DP)` 得 0.2
                                                                 // 而非 3）。
    assert_eq!(float_lit_plan("(0.4::DOUBLE PRECISION)"), Rint(0));
    assert_eq!(float_lit_plan("((1.5::DOUBLE PRECISION))"), Rint(2));
    assert_eq!(float_lit_plan("(0.4)::DOUBLE PRECISION"), Rint(0));
}

#[test]
fn should_classify_operand_type_families() {
    use OperandFamily::*;
    assert_eq!(literal_family("3"), Int);
    assert_eq!(literal_family("-7"), Int);
    assert_eq!(literal_family("1.5"), NonInt);
    assert_eq!(literal_family("1e3"), NonInt);
    assert_eq!(literal_family("x::BIGINT"), Int); // cast 强制类型
    assert_eq!(literal_family("0.4::DECIMAL(3,1)"), NonInt);
    assert_eq!(literal_family("0.4::DOUBLE PRECISION"), NonInt);
    assert_eq!(literal_family("x"), Unknown);
    assert_eq!(literal_family("NULL"), Unknown);
    assert_eq!(literal_family("'a'::VARCHAR"), Unknown);
    // 括号包裹同口径：`(0.4::DP)` 属浮点族、`(x::BIGINT)` 属整数族
    assert_eq!(literal_family("(0.4::DOUBLE PRECISION)"), NonInt);
    assert_eq!(literal_family("(x::BIGINT)"), Int);
}

#[test]
fn should_fold_int_percent_float_divisor_via_rint() {
    // Int acc + 浮点字面量除数 → rint 整数替换进绑定形态
    assert_eq!(
        rewrite_mod_zero("SELECT 3 % 0.4::DOUBLE PRECISION").unwrap(),
        format!("SELECT {}", bound("3", "0"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT 3 % 1.5::DOUBLE PRECISION").unwrap(),
        format!("SELECT {}", bound("3", "2"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT 7 % 2.5::DOUBLE PRECISION").unwrap(),
        format!("SELECT {}", bound("7", "2"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT 7 % 0.4::REAL").unwrap(),
        format!("SELECT {}", bound("7", "0"))
    );
    // 括号包裹除数同走 rint 整数替换（十五轮阻断守护）
    assert_eq!(
        rewrite_mod_zero("SELECT 3 % (0.4::DOUBLE PRECISION)").unwrap(),
        format!("SELECT {}", bound("3", "0"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT 3 % ((1.5::DOUBLE PRECISION))").unwrap(),
        format!("SELECT {}", bound("3", "2"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT (3) % (1.5::DOUBLE PRECISION)").unwrap(),
        format!("SELECT {}", bound("(3)", "2"))
    );
}

#[test]
fn should_fold_float_dividend_int_divisor_via_rint() {
    // 对称形态：float-literal % int-family → 被除数 rint 折叠
    // （`1.5::DP % 3` = rint(1.5)=2 % 3 = 2；openGauss 同口径）
    assert_eq!(
        rewrite_mod_zero("SELECT 1.5::DOUBLE PRECISION % 3").unwrap(),
        format!("SELECT {}", bound("2", "3"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT 0.4::DOUBLE PRECISION % 3").unwrap(),
        format!("SELECT {}", bound("0", "3"))
    );
}

#[test]
fn should_keep_numeric_family_percent_native() {
    // 数值族操作数参与 → fmod 口径与 openGauss 数值族一致，原生保留
    assert_eq!(
        rewrite_mod_zero("SELECT 5.5 % 1.5::DOUBLE PRECISION").unwrap(),
        format!("SELECT {}", bound("5.5", "1.5::DOUBLE PRECISION"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT 3 % 0.4").unwrap(),
        format!("SELECT {}", bound("3", "0.4"))
    );
}

#[test]
fn should_keep_mod_call_float_args_native() {
    // mod() 恒数值口径：`mod(3, 0.4::DP)` = 0.2（fmod），不做 int8 解析
    assert_eq!(
        rewrite_mod_zero("SELECT mod(3, 0.4::DOUBLE PRECISION)").unwrap(),
        format!("SELECT {}", bound("3", "0.4::DOUBLE PRECISION"))
    );
}

#[test]
fn should_dispatch_unknown_family_operand_with_typeof() {
    // acc 族不可证（列/表达式）→ ELSE 内嵌 typeof 分派：int 族走
    // int8 解析、其余 fmod——绑定别名保证单次求值
    let got = rewrite_mod_zero("SELECT x % 1.5::DOUBLE PRECISION").unwrap();
    assert!(got.contains("typeof(__sp_mod_a)"), "{got} 缺 typeof 分派");
    assert!(got.contains("CAST(__sp_mod_a AS BIGINT) % 2"), "{got}");
    assert!(got.contains("__sp_mod_a % __sp_mod_b"), "{got}");
}

#[test]
fn should_dispatch_float_divisor_inside_over_spec() {
    // 规约内同口径：typeof 分派内联（无派生表）
    let got =
        rewrite_mod_zero("SELECT SUM(x) OVER (ORDER BY x % 1.5::DOUBLE PRECISION) FROM t").unwrap();
    assert!(got.contains("typeof(x)"), "{got}");
    assert!(got.contains("CAST(x AS BIGINT) % 2"), "{got}");
}

#[test]
fn should_fold_float_divisor_with_count_aggregate_operand() {
    // 十六轮①：COUNT 系聚合结果族可证为整数族（bigint）——unsafe 操作数
    // + 浮点字面量除数按 int8 解析分流，不再整体 BIZ-0136（参照
    // `COUNT(*) % 0.4::DP` = MOD(count, rint→0) = count 本身；
    // `COUNT(*) % 1.5::DP` = count % 2）。
    assert_eq!(
        rewrite_mod_zero("SELECT COUNT(*) % 0.4::DOUBLE PRECISION FROM t").unwrap(),
        "SELECT COUNT(*) FROM t"
    );
    assert_eq!(
        rewrite_mod_zero("SELECT COUNT(*) % 1.5::DOUBLE PRECISION FROM t").unwrap(),
        "SELECT COUNT(*) % 2 FROM t"
    );
    // COUNT(DISTINCT …)/FILTER/OVER 后缀同族；其余聚合仍 Unknown → 拒绝
    assert_eq!(
        rewrite_mod_zero("SELECT COUNT(DISTINCT x) % 1.5::DOUBLE PRECISION FROM t").unwrap(),
        "SELECT COUNT(DISTINCT x) % 2 FROM t"
    );
    for sql in [
        "SELECT SUM(x) % 1.5::DOUBLE PRECISION FROM t",
        "SELECT MIN(x) % 0.4::DOUBLE PRECISION FROM t",
        "SELECT (COUNT(*) + 0.5) % 1.5::DOUBLE PRECISION FROM t",
        "SELECT (SELECT max(y) FROM t2) % 1.5::DOUBLE PRECISION FROM t",
    ] {
        let err = rewrite_mod_zero(sql).unwrap_err();
        assert_eq!(err.code.0, "BIZ-0136", "{sql} => {}", err.message);
    }
}

#[test]
fn should_classify_count_family_only_for_bare_aggregate() {
    use OperandFamily::*;
    assert_eq!(aggregate_family("COUNT(*)"), Int);
    assert_eq!(aggregate_family("count(x)"), Int);
    assert_eq!(aggregate_family("COUNT(*) FILTER (WHERE x > 0)"), Int);
    assert_eq!(aggregate_family("(COUNT(*))"), Int);
    // 复合表达式/typecast/其他聚合 → 不可证
    assert_eq!(aggregate_family("COUNT(*) + 0.5"), Unknown);
    assert_eq!(aggregate_family("COUNT(*)::VARCHAR"), Unknown);
    assert_eq!(aggregate_family("SUM(x)"), Unknown);
    assert_eq!(aggregate_family("x"), Unknown);
}

#[test]
fn should_reject_float_divisor_rint_out_of_int8() {
    // rint 超 int8 且 acc 整数族（openGauss 报 integer out of range）→ BIZ-0136；
    // acc 族不可证时改走运行期 typeof 分派（十七轮③：int 行 CAST 溢出
    // 自然报错、浮点行 fmod，与参照一致）
    let err = rewrite_mod_zero("SELECT 3 % 1e300::DOUBLE PRECISION").unwrap_err();
    assert_eq!(err.code.0, "BIZ-0136");
    let ok = rewrite_mod_zero("SELECT x % 1e300::DOUBLE PRECISION").unwrap();
    assert!(ok.contains("typeof(__sp_mod_a)"), "{ok}");
}

// ── 十四轮复审①：合法类型族补全（NUMBER/DEC/VARCHAR2/NVARCHAR2）──

#[test]
fn should_classify_number_and_dec_as_decimal_family() {
    // NUMBER/DEC 按 DECIMAL 族：s 位小数舍入判零
    assert_eq!(literal_class("0.04::NUMBER(3,1)"), LitClass::Zero);
    assert_eq!(literal_class("0.4::NUMBER(3,1)"), LitClass::NonZero);
    assert_eq!(literal_class("0.04::DEC(10,1)"), LitClass::Zero);
    assert_eq!(literal_class("1::NUMBER(10,0)"), LitClass::NonZero);
    // 裸 NUMBER/DEC 无参数组 → 两侧口径不一 → Other
    assert_eq!(literal_class("0.4::NUMBER"), LitClass::Other);
    assert_eq!(literal_class("0.4::DEC"), LitClass::Other);
}

#[test]
fn should_treat_varchar2_nvarchar2_as_legal_typmod_family() {
    // 十四轮①：VARCHAR2/NVARCHAR2/NUMBER/DEC 入合法性表（openGauss A
    // 实测合法）——经 typemod_legal_in_text 公共面断言
    for ok in [
        "1::VARCHAR2(10)",
        "1::NVARCHAR2(20)",
        "1::NUMBER(10,0)",
        "1::DEC(10,2)",
        "1::VARCHAR2",
    ] {
        assert!(typemod_legal_in_text(ok), "{ok} 应合法");
    }
    for bad in [
        "1::VARCHAR2(0)",
        "1::NUMBER(0,0)",
        "1::NUMBER(1001,0)",
        "1::DECIMAL(3,1)(3,1)", // 重复组毒化仍非法
    ] {
        assert!(!typemod_legal_in_text(bad), "{bad} 应非法");
    }
}

// ── 十四轮复审④ + 十六轮④：极端指数/词法域外字面量显式拒绝 ──

#[test]
fn should_reject_numeric_literal_out_of_gauss_range() {
    // openGauss 实测：|指数|>1000 → "invalid input syntax for type
    // numeric"；小数位 >16383 → "value overflows numeric format"。
    // 改写层显式 BIZ-0136——旧实现 saturating 下溢把
    // `1.0e-9223372036854775808` 当 0 → 零模返回被除数（错误行为
    // 曾被"不 panic"断言固化成绿色）。
    for sql in [
        "SELECT 1 % 1.0e-9223372036854775808",
        "SELECT 1 % 1.0e-9223372036854775808::INTEGER",
        "SELECT x % 1.0e-9223372036854775808::DOUBLE PRECISION",
        "SELECT x % 1.0e+9223372036854775807::DOUBLE PRECISION",
        "SELECT x % 1e-1001::DOUBLE PRECISION",
        "SELECT x % 1e1001",
        "SELECT COUNT(*) % 1.0e-9223372036854775808::DOUBLE PRECISION FROM t",
    ] {
        let err = rewrite_mod_zero(sql).unwrap_err();
        assert_eq!(err.code.0, "BIZ-0136", "{sql} => {}", err.message);
    }
    // 词法域内边界不受影响：|e|=1000 的合法字面量照常分类
    // （`1.0e-300::DP` 值非零、rint→0；`1.0e-1000` 本身 f64 下溢
    // → Underflow，与 openGauss cast out of range 同向拒绝）
    assert_eq!(
        float_lit_plan("1.0e-300::DOUBLE PRECISION"),
        FloatLitPlan::Rint(0)
    );
    assert_eq!(
        float_lit_plan("1.0e-1000::DOUBLE PRECISION"),
        FloatLitPlan::Underflow
    );
    assert!(!float_token_out_of_range_pub("1.0e1000"));
    assert!(float_token_out_of_range_pub("1.0e1001"));
    assert!(float_token_out_of_range_pub("1.0e-1001"));
}

#[test]
fn should_plan_float4_precision_for_real_family() {
    // 十六轮②：REAL/FLOAT4/FLOAT(p≤24) 先按 float4 舍入再 rint——
    // `1.499999999` 的 float4 值是 1.5（rint→2）；裸 FLOAT 与
    // FLOAT(p>24)/DOUBLE 族保持 f64 口径（rint→1）。
    use FloatLitPlan::*;
    for text in [
        "1.499999999::REAL",
        "1.499999999::FLOAT(24)",
        "1.499999999::FLOAT4",
        "(1.499999999::REAL)",
    ] {
        assert_eq!(float_lit_plan(text), Rint(2), "{text}");
    }
    for text in [
        "1.499999999::DOUBLE PRECISION",
        "1.499999999::FLOAT",
        "1.499999999::FLOAT(25)",
        "1.499999999::FLOAT(53)",
        "1.499999999::FLOAT8",
    ] {
        assert_eq!(float_lit_plan(text), Rint(1), "{text}");
    }
}

#[test]
fn should_fold_real_family_divisor_via_float4_rint() {
    // 端到端形态：`3 % 1.499999999::REAL` = 3 % 2 = 1（参照 openGauss
    // A = 1；旧实现 f64 直解 rint→1 → 3%1=0）。对称被除数同口径：
    // `1.499999999::REAL % 3` = 2 % 3 = 2（参照 2）。
    assert_eq!(
        rewrite_mod_zero("SELECT 3 % 1.499999999::REAL").unwrap(),
        format!("SELECT {}", bound("3", "2"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT 1.499999999::REAL % 3").unwrap(),
        format!("SELECT {}", bound("2", "3"))
    );
    assert_eq!(
        rewrite_mod_zero("SELECT 3 % 1.499999999::FLOAT(24)").unwrap(),
        format!("SELECT {}", bound("3", "2"))
    );
}

#[test]
fn should_classify_long_tail_literal_by_full_comparison() {
    // 十六轮③：`0.`+10002 个 9 `::INTEGER` cast 后舍入为 1（参照）——
    // 旧实现 d>10_000 阈值误判 Zero → unsafe 路径退化为被除数。
    let lit = format!("(0.{} )::INTEGER", "9".repeat(10002));
    let lit = lit.replace(" ", "");
    assert_eq!(literal_class(&lit), LitClass::NonZero);
    // 对照：真正趋零的长尾小数仍判 Zero（0.000…04::DECIMAL(10,1)）
    let tiny = format!("0.{}4::DECIMAL(10,1)", "0".repeat(20));
    assert_eq!(literal_class(&tiny), LitClass::Zero);
}

#[test]
fn should_reject_float_literal_underflowing_target_precision() {
    // openGauss：numeric→float8 下溢报 "out of range"（`1e-324::DP`
    // 拒、`1e-320::DP` 收）→ 改写层 BIZ-0136，不静默按零值走零模。
    use FloatLitPlan::*;
    assert_eq!(float_lit_plan("1e-400::DOUBLE PRECISION"), Underflow);
    assert_eq!(float_lit_plan("1e-46::REAL"), Underflow);
    assert_eq!(float_lit_plan("1e-320::DOUBLE PRECISION"), Rint(0));
    assert_eq!(float_lit_plan("1e-45::REAL"), Rint(0));
    for sql in [
        "SELECT x % 1e-400::DOUBLE PRECISION",
        "SELECT COUNT(*) % 1e-400::DOUBLE PRECISION FROM t",
    ] {
        let err = rewrite_mod_zero(sql).unwrap_err();
        assert_eq!(err.code.0, "BIZ-0136", "{sql} => {}", err.message);
    }
}

/// 词法域判定的测试别名（float_token_out_of_range 为 pub(super)，
/// tests 子模块经 super::operand 路径访问）。
fn float_token_out_of_range_pub(s: &str) -> bool {
    super::operand::float_token_out_of_range(s)
}

// ── 十四轮复审②：MOD 操作数区间定位（gate 收窄依据）──

#[test]
fn should_locate_only_actual_mod_operand_regions() {
    use super::mod_operand_regions;
    let toks = Tokenizer::new("SELECT 7 % 3, x::INT(4) FROM t")
        .tokenize()
        .unwrap();
    let regions = mod_operand_regions("SELECT 7 % 3, x::INT(4) FROM t", &toks);
    // 只含 `7` 与 `3` 两个操作数区间；`x::INT(4)` 不在 MOD 操作数内
    assert_eq!(regions.len(), 2, "{regions:?}");
    // mod() 调用整体标注（实参含 typemod 证据）
    let toks = Tokenizer::new("SELECT mod(x, 0.4::DECIMAL(3,1)(3,1)) FROM t")
        .tokenize()
        .unwrap();
    let regions = mod_operand_regions("SELECT mod(x, 0.4::DECIMAL(3,1)(3,1)) FROM t", &toks);
    assert_eq!(regions.len(), 1, "{regions:?}");
    // 嵌套：`f(y % 1::DOUBLE PRECISION(10))` 内层 % 操作数同样定位
    let toks = Tokenizer::new("SELECT f(y % 1::DOUBLE PRECISION(10)) FROM t")
        .tokenize()
        .unwrap();
    let regions = mod_operand_regions("SELECT f(y % 1::DOUBLE PRECISION(10)) FROM t", &toks);
    assert!(regions.len() >= 2, "{regions:?}");
}
