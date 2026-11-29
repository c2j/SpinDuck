//! PL 中缀 MOD 显式拒绝与 `%` 取余语义守护（GaussDB A 模式实测口径）。
//!
//! 参照实测（2026-11-28 openGauss 5.0.0 容器，A 模式）：
//! - 中缀 `MOD` 在 SQL 与 PL 里**都是语法错误**——含 `7 MOD (3)`、`7 MOD(3)`；
//!   尾随 `mod`（`SELECT 7 mod FROM t`）是别名不报错；`mod(a, b)` 函数形式可用。
//! - `%` 运算符可用：`7 % 3` = 1、`-7 % 3` = -1（符号随被除数）、
//!   `7.5 % 2` = 1.5、`-7.5 % 2` = -1.5；`x % 0` 返回被除数（GaussDB 不报除零，
//!   由 `mod_zero` 改写在 SQL 层实现 `CASE WHEN b=0 THEN a ELSE a % b END`）。
//!
//! SpinDuck 的解析层（ogsql-parser，公共 API，行为问题只记录）对中缀 MOD
//! 是**有损解析**：`x := (v MOD 3)` 与 `RETURN (v MOD 3)` 的语句被整体丢弃、
//! `SELECT 7 MOD 3 INTO v` 丢成 `SELECT 7`——AST 无痕迹，无法在 IR 层检出。
//! 因此拒绝点在词元层：值操作数后跟裸 `MOD`（且后随值类词元）即编译期拒绝
//! （BIZ-0126，参照 SQLSTATE 语法错误域）。四个历史形态
//! （X4.mod / X4.modsql / X4.retmod / X4.lit）全部覆盖。
#![cfg(feature = "native")]

use spinduck_core::{BindMap, DuckExecutor, Engine, RuleRegistry, SpinValue, SqlExecutor};

fn engine() -> Engine {
    let eng = Engine::new(
        Box::new(DuckExecutor::open_in_memory().unwrap()),
        RuleRegistry::default(),
    );
    // modsql 形态的静态 SQL 探针需要 sys_dummy（引擎内建伪表）
    eng.ex
        .execute("CREATE TABLE sys_dummy(dummy VARCHAR)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("INSERT INTO sys_dummy VALUES ('X')", &BindMap::new())
        .unwrap();
    eng
}

/// 用 `v := <expr>; RETURN v` 求值（与 guard_runtime_division_gaussdb 同口径）。
fn eval(eng: &mut Engine, expr: &str) -> SpinValue {
    let sql = format!(
        "CREATE OR REPLACE FUNCTION f_probe RETURN NUMBER IS \
         v NUMBER; BEGIN v := {expr}; RETURN v; END;"
    );
    eng.register(&sql).unwrap();
    eng.call("f_probe", &[])
        .unwrap()
        .return_value
        .unwrap_or_else(|| panic!("f_probe({expr}) returned no value"))
}

fn assert_rejected(eng: &mut Engine, sql: &str) {
    let error = eng.register(sql).unwrap_err();
    assert_eq!(error.code.0, "BIZ-0126", "{sql}");
    assert!(
        error.message.contains("MOD") && error.message.contains("mod(a, b)"),
        "{sql} => {}",
        error.message
    );
}

#[test]
fn should_reject_infix_mod_in_pl_assignment() {
    let mut eng = engine();
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f1 RETURN NUMBER IS \
         v NUMBER := 7; x NUMBER; BEGIN x := (v MOD 3); RETURN x; END;",
    );
}

#[test]
fn should_reject_infix_mod_in_pl_return() {
    let mut eng = engine();
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f2 RETURN NUMBER IS \
         v NUMBER := 7; BEGIN RETURN (v MOD 3); END;",
    );
}

#[test]
fn should_reject_infix_mod_in_static_sql() {
    let mut eng = engine();
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f3 RETURN NUMBER IS \
         v NUMBER; BEGIN SELECT 7 MOD 3 INTO v FROM sys_dummy; RETURN v; END;",
    );
}

#[test]
fn should_reject_infix_mod_in_return_literal() {
    // 历史上这条拆成 `RETURN 7` + SQL 语句 "MOD 3" 报 ENG-0022；词元扫描
    // 统一为 BIZ-0126（编译失败的行为不变，错误码与参照语义对齐）。
    let mut eng = engine();
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f4 RETURN NUMBER IS BEGIN RETURN 7 MOD 3; END;",
    );
}

#[test]
fn should_reject_infix_mod_before_parenthesized_operand() {
    // 参照实测：`7 MOD (3)` 与 `7 MOD(3)` 都是语法错误，函数形式 mod (7,3) 可用。
    let mut eng = engine();
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f5 RETURN NUMBER IS \
         x NUMBER; BEGIN x := 7 MOD (3); RETURN x; END;",
    );
}

#[test]
fn should_reject_infix_mod_with_null_operands() {
    // 三轮复审阻断 1：`7 mod null` / `null mod 3` 曾登记成功并静默返回 NULL
    // （NULL 是 Keyword 词元，旧词元类未覆盖）——统一收敛 BIZ-0126。
    let mut eng = engine();
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f_n1 RETURN NUMBER IS \
         x NUMBER; BEGIN x := 7 mod null; RETURN x; END;",
    );
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f_n2 RETURN NUMBER IS \
         v NUMBER; BEGIN SELECT 7 mod null INTO v FROM sys_dummy; RETURN v; END;",
    );
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f_n3 RETURN NUMBER IS \
         x NUMBER; BEGIN x := null mod 3; RETURN x; END;",
    );
}

#[test]
fn should_reject_infix_mod_with_string_operand() {
    // 三轮复审阻断 1：`'x' mod 3` 曾落 ENG-0022（错码）——字符串是值词元。
    let mut eng = engine();
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f_s1 RETURN NUMBER IS \
         x NUMBER; BEGIN x := 'x' mod 3; RETURN x; END;",
    );
}

#[test]
fn should_reject_infix_mod_with_keyword_value_operands() {
    // 三轮复审阻断 1：CASE/关键字值形态同样是值表达式边界。
    let mut eng = engine();
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f_k1 RETURN NUMBER IS \
         x NUMBER; BEGIN x := 7 mod case when 1 = 1 then 2 else 3 end; RETURN x; END;",
    );
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f_k2 RETURN NUMBER IS \
         x NUMBER; BEGIN x := 7 mod current_date; RETURN x; END;",
    );
}

#[test]
fn should_keep_trailing_mod_alias_working() {
    // `SELECT 7 mod INTO v`：mod 是列别名（参照合法）——不得误伤。
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_a1 RETURN NUMBER IS \
         v NUMBER; BEGIN SELECT 7 mod INTO v FROM sys_dummy; RETURN v; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_a1", &[]).unwrap().return_value,
        Some(SpinValue::Int(7))
    );
}

#[test]
fn should_ignore_mod_in_comments_and_strings() {
    // 注释与字符串字面量里的 MOD 不误伤；语句本身合法（mod 函数形式 + 字符串）
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f6 RETURN NUMBER IS \
         -- 注释里的 v MOD 3 不触发\n \
         x NUMBER; BEGIN /* block MOD 3 */ x := 'MOD'; RETURN x; END;";
    eng.register(sql).unwrap();
    let r = eng.call("f6", &[]).unwrap();
    assert_eq!(r.return_value, Some(SpinValue::Str("MOD".into())));
}

#[test]
fn should_keep_mod_function_form_working() {
    let mut eng = engine();
    assert_eq!(eval(&mut eng, "mod(7, 3)"), SpinValue::Int(1));
    assert_eq!(eval(&mut eng, "mod (7, 3)"), SpinValue::Int(1));
}

#[test]
fn should_modulo_integers_like_gaussdb_percent() {
    let mut eng = engine();
    // 7 % 3 = 1；-7 % 3 = -1（符号随被除数）
    assert_eq!(eval(&mut eng, "7 % 3"), SpinValue::Int(1));
    assert_eq!(eval(&mut eng, "-7 % 3"), SpinValue::Int(-1));
    assert_eq!(eval(&mut eng, "0 % 3"), SpinValue::Int(0));
}

#[test]
fn should_modulo_decimals_like_gaussdb_percent() {
    let mut eng = engine();
    // 7.5 % 2 = 1.5；-7.5 % 2 = -1.5（实测定标：小数位取操作数较大者）
    assert_eq!(eval(&mut eng, "7.5 % 2"), SpinValue::Decimal(15, 38, 1));
    assert_eq!(eval(&mut eng, "-7.5 % 2"), SpinValue::Decimal(-15, 38, 1));
    assert_eq!(eval(&mut eng, "7 % 2.0"), SpinValue::Decimal(10, 38, 1));
}

#[test]
fn should_return_dividend_on_zero_modulus_like_gaussdb() {
    // 参照实测（openGauss 5.0.0 A 模式）：MOD(n, 0) = n（Oracle 语义，返回被除数
    // 而非报除零）；`7 % null` = NULL（既有 NULL 传播覆盖）。
    let mut eng = engine();
    assert_eq!(eval(&mut eng, "7 % 0"), SpinValue::Int(7));
    assert_eq!(eval(&mut eng, "-7 % 0"), SpinValue::Int(-7));
    assert_eq!(eval(&mut eng, "0 % 0"), SpinValue::Int(0));
    assert_eq!(eval(&mut eng, "7.5 % 0"), SpinValue::Decimal(75, 38, 1));
    assert_eq!(eval(&mut eng, "mod(7, 0)"), SpinValue::Int(7));
    assert_eq!(eval(&mut eng, "mod(0, 0)"), SpinValue::Int(0));
}

#[test]
fn should_return_dividend_on_zero_modulus_in_static_sql() {
    // SQL 通道同语义：内核 `%`/mod() 零除得 NULL，须改写为 CASE WHEN（V59.1）
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_sz RETURN NUMBER IS \
         v NUMBER; BEGIN SELECT 7 % 0 INTO v FROM sys_dummy; RETURN v; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_sz", &[]).unwrap().return_value,
        Some(SpinValue::Int(7))
    );
    let sql = "CREATE OR REPLACE FUNCTION f_sm RETURN NUMBER IS \
         v NUMBER; BEGIN SELECT mod(7, 0) INTO v FROM sys_dummy; RETURN v; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_sm", &[]).unwrap().return_value,
        Some(SpinValue::Int(7))
    );
}

#[test]
fn should_return_zero_for_int_min_mod_minus_one() {
    // 参照实测：int8 % -1 = 0（内核特判防溢出）；本仓 i64::MIN % -1 曾报 BIZ-112
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_mm RETURN NUMBER IS \
         v NUMBER; x NUMBER; BEGIN \
         v := -9223372036854775807 - 1; x := v % -1; RETURN x; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_mm", &[]).unwrap().return_value,
        Some(SpinValue::Int(0))
    );
}

#[test]
fn should_evaluate_volatile_mod_operand_once() {
    // 三轮复审阻断 2：旧改写把 acc/b 文本各复制两份，`nextval` 被求值两次
    // （序列游标推进两次、余数取第二次值）。操作数绑定形态下只出现一次。
    let mut eng = engine();
    eng.ex
        .execute("CREATE SEQUENCE seq_mod_guard", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("CREATE SEQUENCE seq_mod_guard_fn", &BindMap::new())
        .unwrap();
    let sql = "CREATE OR REPLACE FUNCTION f_nv RETURN NUMBER IS \
         v NUMBER; BEGIN SELECT 7 % nextval('seq_mod_guard') INTO v FROM sys_dummy; RETURN v; END;";
    eng.register(sql).unwrap();
    // nextval 首值 1：7 % 1 = 0；若被求值两次则余数取第二次值且游标推进两次
    assert_eq!(
        eng.call("f_nv", &[]).unwrap().return_value,
        Some(SpinValue::Int(0))
    );
    let mut s = eng
        .ex
        .query("SELECT currval('seq_mod_guard')", &BindMap::new())
        .unwrap();
    assert_eq!(s.fetch_many(1)[0][0], SpinValue::Int(1));
    // mod() 函数形式同口径
    let sql = "CREATE OR REPLACE FUNCTION f_nvm RETURN NUMBER IS \
         v NUMBER; BEGIN SELECT mod(7, nextval('seq_mod_guard_fn')) INTO v FROM sys_dummy; RETURN v; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_nvm", &[]).unwrap().return_value,
        Some(SpinValue::Int(0))
    );
    let mut s = eng
        .ex
        .query("SELECT currval('seq_mod_guard_fn')", &BindMap::new())
        .unwrap();
    assert_eq!(s.fetch_many(1)[0][0], SpinValue::Int(1));
}

#[test]
fn should_fold_zero_mod_chain_in_static_sql() {
    // 嵌套链 `1 % 0 % 5 % 0`：((1%0)=1) %5=1，末位零模返回被除数 → 1
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_ch RETURN NUMBER IS \
         v NUMBER; BEGIN SELECT 1 % 0 % 5 % 0 INTO v FROM sys_dummy; RETURN v; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_ch", &[]).unwrap().return_value,
        Some(SpinValue::Int(1))
    );
}

#[test]
fn should_keep_aggregate_operand_context_in_grouped_count() {
    // V61 三轮复审阻断①：`COUNT(*) % 2` 的操作数若被移入无 FROM 派生表，
    // COUNT 变成派生表单行计数 → 每组值错误。unsafe 操作数 + 非零字面量
    // 除数走内核原生 `%`，聚合上下文与基数保持。
    // grouped_nums：x=1 三行、x=2 两行 → COUNT 3%2=1、2%2=0。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE grouped_nums(x BIGINT)",
        "INSERT INTO grouped_nums VALUES (1),(1),(1),(2),(2)",
        "CREATE TABLE out_grp(a BIGINT, b BIGINT)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let sql = "CREATE PROCEDURE p_grp IS BEGIN \
        FOR r IN SELECT x, COUNT(*) % 2 AS m FROM grouped_nums GROUP BY x LOOP \
        INSERT INTO out_grp VALUES (r.x, r.m); END LOOP; END;";
    eng.register(sql).unwrap();
    eng.call("p_grp", &[]).unwrap();
    let got = eng
        .ex
        .query("SELECT a, b FROM out_grp ORDER BY a", &BindMap::new())
        .unwrap()
        .fetch_many(10);
    assert_eq!(
        got,
        vec![
            vec![SpinValue::Int(1), SpinValue::Int(1)],
            vec![SpinValue::Int(2), SpinValue::Int(0)],
        ]
    );
}

#[test]
fn should_keep_aggregate_operand_cardinality_without_group_by() {
    // V61 三轮复审阻断②：无 GROUP BY 的 `COUNT(*) % 2` 若被改写，
    // 结果从一行变成基表行数（旧实现实测三行）。非零字面量除数走
    // 内核原生 `%`，聚合基数不变。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE nums(x BIGINT)",
        "INSERT INTO nums VALUES (1),(2),(3),(4)",
        "CREATE TABLE out_cnt(a BIGINT, b BIGINT)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let sql = "CREATE PROCEDURE p_cnt IS BEGIN \
        FOR r IN SELECT COUNT(*) % 2 AS m, 0 AS z FROM nums LOOP \
        INSERT INTO out_cnt VALUES (r.m, r.z); END LOOP; END;";
    eng.register(sql).unwrap();
    eng.call("p_cnt", &[]).unwrap();
    let got = eng
        .ex
        .query("SELECT a, b FROM out_cnt", &BindMap::new())
        .unwrap()
        .fetch_many(10);
    // COUNT(*)=4 → 4%2=0，且只产生一行
    assert_eq!(got, vec![vec![SpinValue::Int(0), SpinValue::Int(0)]]);
}

#[test]
fn should_keep_window_operand_context() {
    // V61 三轮复审阻断③：`SUM(x) OVER () % 2` 的窗口函数进派生表是
    // 语法错误（KERNEL-0010）。unsafe 操作数 + 非零字面量除数原样走
    // 内核。`OVER (ORDER BY x)` 行级累计和 1,3,6,10 → %2 = 1,1,0,0。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE wnums(x BIGINT)",
        "INSERT INTO wnums VALUES (1),(2),(3),(4)",
        "CREATE TABLE out_win(a BIGINT, b BIGINT)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let sql = "CREATE PROCEDURE p_win IS BEGIN \
        FOR r IN SELECT x, SUM(x) OVER (ORDER BY x) % 2 AS m FROM wnums \
        ORDER BY x LOOP \
        INSERT INTO out_win VALUES (r.x, r.m); END LOOP; END;";
    eng.register(sql).unwrap();
    eng.call("p_win", &[]).unwrap();
    let got = eng
        .ex
        .query("SELECT a, b FROM out_win ORDER BY a", &BindMap::new())
        .unwrap()
        .fetch_many(10);
    assert_eq!(
        got,
        vec![
            vec![SpinValue::Int(1), SpinValue::Int(1)],
            vec![SpinValue::Int(2), SpinValue::Int(1)],
            vec![SpinValue::Int(3), SpinValue::Int(0)],
            vec![SpinValue::Int(4), SpinValue::Int(0)],
        ]
    );
}

#[test]
fn should_fold_zero_mod_inside_window_spec() {
    // 五轮复审阻断：`OVER (ORDER BY x % 0)` 规约内不能进派生表——
    // 字面量 0 内联折叠 `x % 0` → `x`，窗口累计语义保持。
    // wnums (1,2,3)：ORDER BY x → 累计和 1,3,6。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE wspec(x BIGINT)",
        "INSERT INTO wspec VALUES (3),(1),(2)",
        "CREATE TABLE out_wspec(a BIGINT, b BIGINT)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let sql = "CREATE PROCEDURE p_wspec IS BEGIN \
        FOR r IN SELECT x, SUM(x) OVER (ORDER BY x % 0) AS m FROM wspec \
        ORDER BY x LOOP \
        INSERT INTO out_wspec VALUES (r.x, r.m); END LOOP; END;";
    eng.register(sql).unwrap();
    eng.call("p_wspec", &[]).unwrap();
    let got = eng
        .ex
        .query("SELECT a, b FROM out_wspec ORDER BY a", &BindMap::new())
        .unwrap()
        .fetch_many(10);
    assert_eq!(
        got,
        vec![
            vec![SpinValue::Int(1), SpinValue::Int(1)],
            vec![SpinValue::Int(2), SpinValue::Int(3)],
            vec![SpinValue::Int(3), SpinValue::Int(6)],
        ]
    );
}

#[test]
fn should_reject_variable_divisor_inside_window_spec() {
    // 规约内变量除数无法证明 ≠0：绑定形态不可用 → 显式 BIZ-0136，
    // 不静默回落内核 NULL 语义。
    let mut eng = engine();
    eng.ex
        .execute("CREATE TABLE wspec2(x BIGINT)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("INSERT INTO wspec2 VALUES (1),(2)", &BindMap::new())
        .unwrap();
    let sql = "CREATE PROCEDURE p_wrej IS \
        d NUMBER; BEGIN \
        SELECT SUM(x) OVER (ORDER BY x % d) INTO d FROM wspec2; END;";
    let error = eng.register(sql).unwrap_err();
    assert_eq!(error.code.0, "BIZ-0136", "{error:?}");
}

#[test]
fn should_reject_aggregate_operand_with_variable_divisor_e2e() {
    // unsafe 操作数 + 不可判定除数 → 显式 BIZ-0136，不静默分歧
    // （内核 % 零模=NULL vs MOD(n,0)=n 口径不同，必须 fail-loud）。
    let mut eng = engine();
    eng.ex
        .execute("CREATE TABLE nums(x BIGINT)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("INSERT INTO nums VALUES (1),(2)", &BindMap::new())
        .unwrap();
    let sql = "CREATE PROCEDURE p_rej IS \
        d NUMBER; BEGIN \
        SELECT COUNT(*) % d INTO d FROM nums; END;";
    let error = eng.register(sql).unwrap_err();
    assert_eq!(error.code.0, "BIZ-0136", "{error:?}");
}

#[test]
fn should_reject_infix_mod_with_unary_plus_operand() {
    // 参照实测 `7 mod +3` 是语法错误（一元 + 不是值起始），与 `-` 同口径
    let mut eng = engine();
    assert_rejected(
        &mut eng,
        "CREATE OR REPLACE FUNCTION f6 RETURN NUMBER IS \
         x NUMBER; BEGIN x := 7 mod +3; RETURN x; END;",
    );
}

#[test]
fn should_chain_mod_call_into_outer_percent_zero() {
    // 六轮复审阻断 1：`mod(x, 2) % 0` 混合链——mod() 是完整左操作数
    // 继续外层 % 链；% 0 返回被除数 = mod(x,2)。wmix (1,2,3) → 1,0,1。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE wmix(x BIGINT)",
        "INSERT INTO wmix VALUES (1),(2),(3)",
        "CREATE TABLE out_mix(a BIGINT, b BIGINT)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let sql = "CREATE PROCEDURE p_mix IS BEGIN \
        FOR r IN SELECT x, mod(x, 2) % 0 AS m FROM wmix ORDER BY x LOOP \
        INSERT INTO out_mix VALUES (r.x, r.m); END LOOP; END;";
    eng.register(sql).unwrap();
    eng.call("p_mix", &[]).unwrap();
    let got = eng
        .ex
        .query("SELECT a, b FROM out_mix ORDER BY a", &BindMap::new())
        .unwrap()
        .fetch_many(10);
    assert_eq!(
        got,
        vec![
            vec![SpinValue::Int(1), SpinValue::Int(1)],
            vec![SpinValue::Int(2), SpinValue::Int(0)],
            vec![SpinValue::Int(3), SpinValue::Int(1)],
        ]
    );
}

#[test]
fn should_chain_mod_call_into_outer_percent_inside_window_spec() {
    // 规约内同口径：`mod(x,2) % 0` → `x % 2`；ORDER BY 键 1,0,1——
    // x=2 先累计（m=2），x=1/x=3 同键 peer 组共享帧（m=2+1+3=6）→
    // x 序输出 m = 6,2,6。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE wmix2(x BIGINT)",
        "INSERT INTO wmix2 VALUES (1),(2),(3)",
        "CREATE TABLE out_mix2(a BIGINT, b BIGINT)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let sql = "CREATE PROCEDURE p_mix2 IS BEGIN \
        FOR r IN SELECT x, SUM(x) OVER (ORDER BY mod(x, 2) % 0) AS m \
        FROM wmix2 ORDER BY x LOOP \
        INSERT INTO out_mix2 VALUES (r.x, r.m); END LOOP; END;";
    eng.register(sql).unwrap();
    eng.call("p_mix2", &[]).unwrap();
    let got = eng
        .ex
        .query("SELECT a, b FROM out_mix2 ORDER BY a", &BindMap::new())
        .unwrap()
        .fetch_many(10);
    assert_eq!(
        got,
        vec![
            vec![SpinValue::Int(1), SpinValue::Int(6)],
            vec![SpinValue::Int(2), SpinValue::Int(2)],
            vec![SpinValue::Int(3), SpinValue::Int(6)],
        ]
    );
}

#[test]
fn should_fold_zero_mod_after_keyword_call() {
    // 六轮复审阻断 2：COALESCE 是 Keyword——Keyword+LParen 通用主元。
    // `coalesce(null, 7) % 0` → 被除数 coalesce(null,7)=7。
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_kw RETURN NUMBER IS \
         v NUMBER; BEGIN \
         SELECT coalesce(null, 7) % 0 INTO v FROM sys_dummy; RETURN v; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_kw", &[]).unwrap().return_value,
        Some(SpinValue::Int(7))
    );
}

#[test]
fn should_chain_typecasted_mod_call_as_percent_operand() {
    // 七轮复审阻断 1：`mod(1, 2)::INTEGER % 0`——mod() 闭括号与 % 之间
    // 插 ::TYPE 类型后缀，旧实现只看紧邻词元判 % → 外层 % 0 漏改写
    // 静默走内核 NULL（参照 openGauss A=1）。mod() 含类型后缀是完整
    // 左操作数继续 % 链：% 0 返回被除数 = mod(1,2)::int = 1。
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_tc RETURN NUMBER IS \
         v NUMBER; BEGIN \
         SELECT mod(1, 2)::INTEGER % 0 INTO v FROM sys_dummy; RETURN v; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_tc", &[]).unwrap().return_value,
        Some(SpinValue::Int(1))
    );
}

#[test]
fn should_treat_minus_after_typecast_literal_as_binary() {
    // 七轮复审阻断 2：`'10000'::INTEGER - 7 % 1000`——typecast 类型词
    // （INTEGER 是 Keyword）是操作数结尾，二元 - 不得误判一元吞入
    // % 左操作数（旧产物 `'10000'::INTEGER (SELECT …)` 非法 SQL；
    // 参照 10000 - (7 % 1000) = 9993）。
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_tm RETURN NUMBER IS \
         v NUMBER; BEGIN \
         SELECT '10000'::INTEGER - 7 % 1000 INTO v FROM sys_dummy; RETURN v; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_tm", &[]).unwrap().return_value,
        Some(SpinValue::Int(9993))
    );
}

#[test]
fn should_return_dividend_when_casted_fractional_divisor_is_zero() {
    // 八轮复审阻断 1：`COUNT(*) % 0.4::INTEGER`——整数族 cast 四舍五入
    // 0.4→0，除数实为 0 → MOD 语义返回被除数 COUNT(*)=3（参照 3；
    // 旧实现 literal_class 剥 cast 按 0.4 判 NonZero → 内核 % → NULL）。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE cfrac(x BIGINT)",
        "INSERT INTO cfrac VALUES (1),(2),(3)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let sql = "CREATE OR REPLACE FUNCTION f_cf RETURN NUMBER IS \
         v NUMBER; BEGIN \
         SELECT COUNT(*) % 0.4::INTEGER INTO v FROM cfrac; RETURN v; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_cf", &[]).unwrap().return_value,
        Some(SpinValue::Int(3))
    );
}

#[test]
fn should_fold_casted_fractional_zero_divisor_inside_window_spec() {
    // 规约内同口径：`x % 0.4::INTEGER` → `x`（除数 cast 后为 0）。
    // wspec (1,2,3)：ORDER BY x → 累计和 1,3,6（参照；旧实现 NonZero
    // 保留 → ORDER BY 键全 0 → 6,6,6）。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE wcf(x BIGINT)",
        "INSERT INTO wcf VALUES (3),(1),(2)",
        "CREATE TABLE out_wcf(a BIGINT, b BIGINT)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let sql = "CREATE PROCEDURE p_wcf IS BEGIN \
        FOR r IN SELECT x, SUM(x) OVER (ORDER BY x % 0.4::INTEGER) AS m \
        FROM wcf ORDER BY x LOOP \
        INSERT INTO out_wcf VALUES (r.x, r.m); END LOOP; END;";
    eng.register(sql).unwrap();
    eng.call("p_wcf", &[]).unwrap();
    let got = eng
        .ex
        .query("SELECT a, b FROM out_wcf ORDER BY a", &BindMap::new())
        .unwrap()
        .fetch_many(10);
    assert_eq!(
        got,
        vec![
            vec![SpinValue::Int(1), SpinValue::Int(1)],
            vec![SpinValue::Int(2), SpinValue::Int(3)],
            vec![SpinValue::Int(3), SpinValue::Int(6)],
        ]
    );
}

#[test]
fn should_chain_multiword_typecast_into_percent_zero() {
    // 八轮复审阻断 2：`1::DOUBLE PRECISION % 0`——多词类型名整体属
    // 主元，% 0 返回被除数 = 1（参照 openGauss = 1；旧实现只消费
    // 一个类型词，PRECISION 留在主元边界外 → % 0 漏改写静默 NULL）。
    // 外层 ::INTEGER 归一化断言值（DOUBLE PRECISION 结果经 SpinValue
    // 为 Decimal，取整后钉 Int(1)）。
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_mw RETURN NUMBER IS \
         v NUMBER; BEGIN \
         SELECT (1::DOUBLE PRECISION % 0)::INTEGER INTO v FROM sys_dummy; \
         RETURN v; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_mw", &[]).unwrap().return_value,
        Some(SpinValue::Int(1))
    );
}

#[test]
fn should_chain_mod_call_multiword_typecast_into_percent_zero() {
    // 九轮复审①推广：mod() 闭括号后的多词类型名（DOUBLE PRECISION）
    // 同样按完整主元边界判 % 接续——`mod(1,2)::DOUBLE PRECISION % 0`
    // → mod=1、1%0=1（参照 openGauss = 1）。
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_mwm RETURN NUMBER IS \
         v NUMBER; BEGIN \
         SELECT (mod(1, 2)::DOUBLE PRECISION % 0)::INTEGER INTO v FROM sys_dummy; \
         RETURN v; END;";
    eng.register(sql).unwrap();
    assert_eq!(
        eng.call("f_mwm", &[]).unwrap().return_value,
        Some(SpinValue::Int(1))
    );
}

#[test]
fn should_reject_aggregate_operand_with_illegal_typemod_divisor() {
    // 九轮复审③：非法 typemod（openGauss 全部报错的形态）不得被
    // cast 后零性分类"救活"——unsafe + Other → BIZ-0136 显式拒绝，
    // 不让 Zero/NonZero 分类丢弃或放行会掩盖内核类型错误的除数。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE ctm(x BIGINT)",
        "INSERT INTO ctm VALUES (1),(2),(3)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    // 注：`DOUBLE PRECISION(10)`/`REAL(10)` 形态在 ogsql-parser 即有损
    // 丢弃参数组（parse error + formatter 输出无参形态），改写层不可达——
    // 上游限制已登记 validation.md；此处用参数组可幸存到文本层的
    // `FLOAT(0)`（p∉1..=53，openGauss 报错）钉住同一判定。
    for (fname, expr) in [
        ("f_tm1", "0.4::DECIMAL(0,0)"),
        ("f_tm2", "1::BIGINT(10)"),
        ("f_tm3", "0.4::FLOAT(0)"),
    ] {
        let sql = format!(
            "CREATE OR REPLACE FUNCTION {fname} RETURN NUMBER IS \
             v NUMBER; BEGIN SELECT COUNT(*) % {expr} INTO v FROM ctm; RETURN v; END;"
        );
        let error = eng.register(&sql).unwrap_err();
        assert_eq!(error.code.0, "BIZ-0136", "{expr} => {}", error.message);
    }
}

#[test]
fn should_reject_illegal_typemod_on_safe_percent_operands() {
    // 十一轮复审①：BIGINT/INT 不收 typemod（openGauss 语法错误）。
    // 安全操作数不经 literal_class——旧实现原样进绑定形态，DuckDB 对
    // typemod 不校验 → 静默"注册成功"与参照分歧；operand_of typemod
    // 总检 → BIZ-0136。SELECT INTO 通道 formatter 保留 `::BIGINT(10)`。
    let mut eng = engine();
    for (fname, expr) in [("f_ti1", "1::BIGINT(10)"), ("f_ti2", "1::INT(4)")] {
        let sql = format!(
            "CREATE OR REPLACE FUNCTION {fname} RETURN NUMBER IS \
             v NUMBER; BEGIN SELECT 7 % {expr} INTO v FROM sys_dummy; \
             RETURN v; END;"
        );
        let error = eng.register(&sql).unwrap_err();
        assert_eq!(error.code.0, "BIZ-0136", "{expr} => {}", error.message);
    }
}

#[test]
fn should_reject_illegal_typemod_in_dynamic_sql_channel() {
    // 十一轮复审②③：动态 SQL 字符串原文直达 rewrite_sql 全管线。
    // 分层拒绝口径：
    // - 语法级非法（`::DOUBLE PRECISION(10)` 参数组、`T(p)(q)` 重复组）
    //   ogsql 解析失败 → BIZ-0061 显式拒绝（不静默接受）；
    // - 语法合法但 openGauss 非法（`::BIGINT(10)` 整型族不收 typemod）
    //   解析通过 → operand_of typemod 总检 → BIZ-0136。
    // （静态 PL 通道的同款形态被 PL 解析截断 sql_text——上游有损
    // 解析，登记 validation.md。）
    let mut eng = engine();
    eng.ex
        .execute("CREATE TABLE cdup(x BIGINT)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("INSERT INTO cdup VALUES (1),(2),(3)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("CREATE TABLE out_ti(v BIGINT)", &BindMap::new())
        .unwrap();
    for (pname, dyn_sql, want) in [
        (
            "p_dyn1",
            "INSERT INTO out_ti SELECT 7 % 1::DOUBLE PRECISION(10) FROM sys_dummy",
            "BIZ-0061",
        ),
        (
            "p_dyn2",
            "INSERT INTO out_ti SELECT COUNT(*) % 0.4::DECIMAL(3, 1)(3, 1) FROM cdup",
            "BIZ-0061",
        ),
        (
            "p_dyn3",
            "INSERT INTO out_ti SELECT 7 % 1::BIGINT(10) FROM sys_dummy",
            "BIZ-0136",
        ),
    ] {
        let sql = format!(
            "CREATE PROCEDURE {pname} IS BEGIN \
             EXECUTE IMMEDIATE '{dyn_sql}'; END;"
        );
        eng.register(&sql).unwrap();
        let error = eng.call(pname, &[]).unwrap_err();
        assert_eq!(error.code.0, want, "{dyn_sql} => {}", error.message);
    }
}

#[test]
fn should_fold_legal_decimal_typemod_zero_divisor_like_gaussdb() {
    // 十二轮矩阵⑦回归守护：`0.04::DECIMAL(3, 1)` 合法 typemod、cast 后
    // 值 0.0（scale=1 四舍五入）→ MOD(n,0)=n 返回被除数（参照 9）。
    // 覆盖安全路径（绑定形态 CASE）、unsafe 路径（literal_class→Zero
    // 退化）、mod() 函数形式与窗口规约 spec 四格。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE cdtm(x BIGINT)",
        "INSERT INTO cdtm VALUES (1),(2),(3)",
        "CREATE TABLE out_dtm(a BIGINT, b BIGINT)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    for (fname, expr, from, want) in [
        ("f_dt1", "9 % 0.04::DECIMAL(3, 1)", "sys_dummy", "dec9"),
        ("f_dt2", "mod(9, 0.04::DECIMAL(3,1))", "sys_dummy", "dec9"),
        ("f_dt3", "COUNT(*) % 0.04::DECIMAL(3, 1)", "cdtm", "int3"),
    ] {
        let sql = format!(
            "CREATE OR REPLACE FUNCTION {fname} RETURN NUMBER IS \
             v NUMBER; BEGIN SELECT {expr} INTO v FROM {from}; RETURN v; END;"
        );
        eng.register(&sql).unwrap();
        let got = eng.call(fname, &[]).unwrap().return_value;
        match want {
            "dec9" => assert_eq!(got, Some(SpinValue::Decimal(90, 38, 1)), "{expr}"),
            _ => assert_eq!(got, Some(SpinValue::Int(3)), "{expr}"),
        }
    }
    // 窗口规约 spec 同口径：除数折叠为 0 → ORDER BY 键 = x 本身
    // （累计和 1,3,6，参照同 `0.4::INTEGER` 形态）。
    let sql = "CREATE PROCEDURE p_dtm IS BEGIN \
        FOR r IN SELECT x, SUM(x) OVER (ORDER BY x % 0.04::DECIMAL(3, 1)) AS m \
        FROM cdtm ORDER BY x LOOP \
        INSERT INTO out_dtm VALUES (r.x, r.m); END LOOP; END;";
    eng.register(sql).unwrap();
    eng.call("p_dtm", &[]).unwrap();
    let got = eng
        .ex
        .query("SELECT a, b FROM out_dtm ORDER BY a", &BindMap::new())
        .unwrap()
        .fetch_many(10);
    assert_eq!(
        got,
        vec![
            vec![SpinValue::Int(1), SpinValue::Int(1)],
            vec![SpinValue::Int(2), SpinValue::Int(3)],
            vec![SpinValue::Int(3), SpinValue::Int(6)],
        ]
    );
}

#[test]
fn should_reject_double_precision_typemod_in_select_into_channel() {
    // 十三轮复审①：`::DOUBLE PRECISION(10)`——多词类型+参数组组合。
    // SELECT INTO 通道经 formatter 有损重建（参数组在上游即被丢弃），
    // 改写层 operand_of 不可达 → 原文侧 typemod 总检 → BIZ-0136
    // （openGauss：语法错误；此前实测注册成功、调用静默 NULL）。
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_r13dp RETURN NUMBER IS \
              v NUMBER; BEGIN SELECT 7 % 1::DOUBLE PRECISION(10) INTO v \
              FROM sys_dummy; RETURN v; END;";
    let error = eng.register(sql).unwrap_err();
    assert_eq!(error.code.0, "BIZ-0136", "{}", error.message);
}

#[test]
fn should_reject_duplicate_type_params_in_select_into_channel() {
    // 十三轮复审②：`::DECIMAL(3,1)(3,1)` 重复参数组——毒化空 vec 须在
    // unsafe 分支（COUNT(*) 聚合操作数）同样生效。SELECT INTO 通道
    // formatter 丢弃第二组 → 原文侧总检 → BIZ-0136。
    let mut eng = engine();
    eng.ex
        .execute("CREATE TABLE cdup(x BIGINT)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("INSERT INTO cdup VALUES (1),(2),(3)", &BindMap::new())
        .unwrap();
    let sql = "CREATE OR REPLACE FUNCTION f_r13dup RETURN NUMBER IS \
              v NUMBER; BEGIN SELECT COUNT(*) % 0.4::DECIMAL(3, 1)(3, 1) \
              INTO v FROM cdup; RETURN v; END;";
    let error = eng.register(sql).unwrap_err();
    assert_eq!(error.code.0, "BIZ-0136", "{}", error.message);
}

#[test]
fn scratch_duck_semantics() {
    use spinduck_core::{BindMap, DuckExecutor};
    let ex = DuckExecutor::open_in_memory().unwrap();
    for sql in [
        "SELECT 3 % 0.4::DOUBLE PRECISION AS v",
        "SELECT 3 % 1.5::DOUBLE PRECISION AS v",
        "SELECT 3 % 2.5::DOUBLE PRECISION AS v",
        "SELECT 1.5::DOUBLE PRECISION % 3 AS v",
        "SELECT 1.5::DOUBLE PRECISION::BIGINT AS v",
        "SELECT 2.5::DOUBLE PRECISION::BIGINT AS v",
        "SELECT -2.5::DOUBLE PRECISION::BIGINT AS v",
        "SELECT round(2.5::DOUBLE) AS v",
        "SELECT round(3.5::DOUBLE) AS v",
        "SELECT round(-2.5::DOUBLE) AS v",
        "SELECT typeof(3) AS v",
        "SELECT typeof(3::BIGINT) AS v",
        "SELECT typeof(1.5) AS v",
        "SELECT typeof(1.5::DOUBLE PRECISION) AS v",
        "SELECT 5.5 % 1.5::DOUBLE PRECISION AS v",
        "SELECT 5.5::NUMERIC % 1.5::DOUBLE PRECISION AS v",
        "SELECT -5.5::NUMERIC % 1.5::DOUBLE PRECISION AS v",
        "SELECT 3 % 1e19::DOUBLE PRECISION AS v",
    ] {
        let r = ex.query(sql, &BindMap::new());
        match r {
            Ok(mut s) => eprintln!("VAL {sql} => {:?}", s.fetch_many(1)),
            Err(e) => eprintln!("ERR {sql} => {}", e.message.lines().next().unwrap_or("")),
        }
    }
}

// ── 十四轮复审：浮点除数 int8 解析 / 合法类型族 / gate 收窄 ──

/// SELECT INTO 通道求值助手（与上文 f_* 形态同口径）。
fn eval_select(eng: &mut Engine, expr: &str) -> SpinValue {
    let sql = format!(
        "CREATE OR REPLACE FUNCTION f_ev RETURN NUMBER IS \
         v NUMBER; BEGIN SELECT {expr} INTO v FROM sys_dummy; RETURN v; END;"
    );
    eng.register(&sql)
        .unwrap_or_else(|e| panic!("{expr} register: {e}"));
    eng.call("f_ev", &[])
        .unwrap()
        .return_value
        .unwrap_or_else(|| panic!("{expr} returned no value"))
}

#[test]
fn should_resolve_int_percent_float_divisor_like_gaussdb() {
    // openGauss A 容器实测矩阵：int % <DP/REAL> → int8 解析
    // （浮点侧 rint 半数向偶转 int8，MOD(n,0)=n 保留）。
    // 三族三值互异：本例 int%DP；数值 % 与 mod() 另测。
    for (expr, want) in [
        ("3 % 0.4::DOUBLE PRECISION", SpinValue::Int(3)),
        ("3 % 1.5::DOUBLE PRECISION", SpinValue::Int(1)),
        ("3 % 2.5::DOUBLE PRECISION", SpinValue::Int(1)),
        ("7 % 0.4::DOUBLE PRECISION", SpinValue::Int(7)),
        ("5 % 1.5::DOUBLE PRECISION", SpinValue::Int(1)),
        ("7 % 2.5::DOUBLE PRECISION", SpinValue::Int(1)),
        ("5 % 2.5::DOUBLE PRECISION", SpinValue::Int(1)),
        ("2 % 2.5::DOUBLE PRECISION", SpinValue::Int(0)),
        ("3 % 0.4::REAL", SpinValue::Int(3)),
        ("1.5::DOUBLE PRECISION % 3", SpinValue::Int(2)),
        // 十五轮阻断：整体括号包裹的 cast 除数同走 int8 解析
        ("3 % (0.4::DOUBLE PRECISION)", SpinValue::Int(3)),
        ("3 % ((1.5::DOUBLE PRECISION))", SpinValue::Int(1)),
        ("7 % (0.4::DOUBLE PRECISION)", SpinValue::Int(7)),
        ("5 % (1.5::DOUBLE PRECISION)", SpinValue::Int(1)),
        ("3 % (2.5::DOUBLE PRECISION)", SpinValue::Int(1)),
        ("2 % (2.5::DOUBLE PRECISION)", SpinValue::Int(0)),
        ("(3) % (1.5::DOUBLE PRECISION)", SpinValue::Int(1)),
    ] {
        let mut eng = engine();
        assert_eq!(eval_select(&mut eng, expr), want, "{expr}");
    }
}

#[test]
fn should_keep_numeric_family_and_mod_call_native() {
    // 数值族参与 → fmod 口径（openGauss 数值 % / mod() 同值）；
    // DOUBLE 结果经 from_ref 落 Decimal(…,38,6)。
    for (expr, want) in [
        (
            "5.5 % 1.5::DOUBLE PRECISION",
            SpinValue::Decimal(1_000_000, 38, 6),
        ),
        (
            "mod(3, 0.4::DOUBLE PRECISION)",
            SpinValue::Decimal(200_000, 38, 6),
        ),
        (
            "mod(3, 1.5::DOUBLE PRECISION)",
            SpinValue::Decimal(0, 38, 6),
        ),
    ] {
        let mut eng = engine();
        assert_eq!(eval_select(&mut eng, expr), want, "{expr}");
    }
}

#[test]
fn should_dispatch_column_operand_float_divisor_by_typeof() {
    // acc 族不可证（列）→ typeof 分派：INTEGER 列走 int8 解析。
    // 注：CASE 两分支类型统一为 DOUBLE（ELSE 为 fmod），int 行结果
    // 数值等价但落 Decimal(1.0)——openGauss 返回 int8 1，PL NUMBER
    // 变量侧数值相等。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE t_fd(x INTEGER)",
        "INSERT INTO t_fd VALUES (3),(7)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let sql = "CREATE OR REPLACE FUNCTION f_col RETURN NUMBER IS \
         v NUMBER; BEGIN \
         SELECT x % 1.5::DOUBLE PRECISION INTO v FROM t_fd WHERE x = 3; \
         RETURN v; END;";
    eng.register(sql).unwrap();
    // x=3 INTEGER：int8 解析 rint(1.5)=2 → 3%2=1（CASE 统一 DOUBLE → 1.0）
    assert_eq!(
        eng.call("f_col", &[]).unwrap().return_value,
        Some(SpinValue::Decimal(1_000_000, 38, 6))
    );
}

#[test]
fn should_not_reject_legal_cast_outside_mod_operands() {
    // 十四轮②：例程别处有 `%`/`mod`，合法 cast 不再连带误拒
    // （外部复现：`SELECT 7 % 3` 后 `SELECT 1::NUMBER(10,0)` 注册被拒）。
    // 注册层断言即可——`::NUMBER` 在 DuckDB 目录无此类型（KERNEL-0010），
    // 属内核类型映射既有缺口（声明侧 NUMBER→DECIMAL 规则不覆盖 ::cast），
    // 与本 gate 语义无关；调用期会命中该内核缺口，故只断言注册放行。
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_ns RETURN NUMBER IS \
         a NUMBER; b NUMBER; BEGIN \
         SELECT 7 % 3 INTO a FROM sys_dummy; \
         SELECT 1::NUMBER(10,0) INTO b FROM sys_dummy; \
         RETURN a; END;";
    eng.register(sql).unwrap();
}

#[test]
fn should_fold_float_divisor_with_count_aggregate_like_gaussdb() {
    // 十六轮①：COUNT 结果族可证整数族——unsafe 操作数 + 浮点族字面量
    // 除数按 int8 解析（rint→int8，MOD(n,0)=n），不再 BIZ-0136 误拒。
    // 参照 openGauss A：`COUNT(*) % 0.4::DP` = count（rint→0）；
    // `COUNT(*) % 1.5::DP` = count % 2。cfrac 3 行 → 3 与 1。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE cagg(x BIGINT)",
        "INSERT INTO cagg VALUES (1),(2),(3)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    for (fname, expr, want) in [
        (
            "f_ag1",
            "COUNT(*) % 0.4::DOUBLE PRECISION",
            SpinValue::Int(3),
        ),
        (
            "f_ag2",
            "COUNT(*) % 1.5::DOUBLE PRECISION",
            SpinValue::Int(1),
        ),
        ("f_ag3", "COUNT(*) % 0.4::REAL", SpinValue::Int(3)),
        (
            "f_ag4",
            "COUNT(x) % 1.5::DOUBLE PRECISION",
            SpinValue::Int(1),
        ),
    ] {
        let sql = format!(
            "CREATE OR REPLACE FUNCTION {fname} RETURN NUMBER IS \
             v NUMBER; BEGIN SELECT {expr} INTO v FROM cagg; RETURN v; END;"
        );
        eng.register(&sql)
            .unwrap_or_else(|e| panic!("{expr} register: {e}"));
        assert_eq!(
            eng.call(fname, &[]).unwrap().return_value,
            Some(want),
            "{expr}"
        );
    }
}

#[test]
fn should_still_reject_float_divisor_with_unproven_aggregate() {
    // 其余聚合返回类型依赖参数 → 族不可证 → 仍 BIZ-0136（不误放）。
    let mut eng = engine();
    eng.ex
        .execute("CREATE TABLE sagg(x BIGINT)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("INSERT INTO sagg VALUES (1),(2),(3)", &BindMap::new())
        .unwrap();
    for (fname, expr) in [
        ("f_sg1", "SUM(x) % 1.5::DOUBLE PRECISION"),
        ("f_sg2", "MIN(x) % 0.4::DOUBLE PRECISION"),
    ] {
        let sql = format!(
            "CREATE OR REPLACE FUNCTION {fname} RETURN NUMBER IS \
             v NUMBER; BEGIN SELECT {expr} INTO v FROM sagg; RETURN v; END;"
        );
        let error = eng.register(&sql).unwrap_err();
        assert_eq!(error.code.0, "BIZ-0136", "{expr} => {}", error.message);
    }
}

#[test]
fn should_resolve_real_family_divisor_via_float4_rint() {
    // 十六轮②：REAL/FLOAT(24) 先按 float4 精度舍入再 rint——
    // `1.499999999` 的 float4 值是 1.5（rint→2），f64 直解是
    // 1.499999999（rint→1）。参照 openGauss A：`3 % …::REAL` = 1、
    // `1.499999999::REAL % 3` = 2；裸 FLOAT/DOUBLE 同 DP 口径 = 0/1。
    for (expr, want) in [
        ("3 % 1.499999999::REAL", SpinValue::Int(1)),
        ("3 % 1.499999999::FLOAT(24)", SpinValue::Int(1)),
        ("1.499999999::REAL % 3", SpinValue::Int(2)),
        ("3 % 1.499999999::FLOAT", SpinValue::Int(0)),
        ("3 % 1.499999999::DOUBLE PRECISION", SpinValue::Int(0)),
    ] {
        let mut eng = engine();
        assert_eq!(eval_select(&mut eng, expr), want, "{expr}");
    }
}

#[test]
fn should_reject_numeric_literal_out_of_gauss_range_e2e() {
    // 十六轮④：|指数|>1000 / 小数位 >16383 在 openGauss 是语法/溢出
    // 错误——改写层 BIZ-0136 显式拒绝（旧实现 saturating 下溢静默
    // 按零值走零模返回被除数）。
    let mut eng = engine();
    eng.ex
        .execute("CREATE TABLE t_er(x BIGINT)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("INSERT INTO t_er VALUES (1)", &BindMap::new())
        .unwrap();
    for (fname, expr, from) in [
        (
            "f_er1",
            "1 % 1.0e-9223372036854775808::INTEGER",
            "sys_dummy",
        ),
        (
            "f_er2",
            "x % 1.0e-9223372036854775808::DOUBLE PRECISION",
            "t_er",
        ),
        ("f_er3", "1 % 1e-1001::DOUBLE PRECISION", "sys_dummy"),
    ] {
        let sql = format!(
            "CREATE OR REPLACE FUNCTION {fname} RETURN NUMBER IS \
             v NUMBER; BEGIN SELECT {expr} INTO v FROM {from}; RETURN v; END;"
        );
        let error = eng.register(&sql).unwrap_err();
        assert_eq!(error.code.0, "BIZ-0136", "{expr} => {}", error.message);
    }
}

#[test]
fn should_lock_result_typeof_column_operand_float_divisor() {
    // 十六轮⑤：值语义已对齐（int8 解析），但 CASE 两分支统一后的
    // 结果类型仍是 DECIMAL(38,6)——openGauss `pg_typeof` 参照为
    // integer。类型面漂移是文本改写层无列类型信息的固有限制：
    // typeof 分派必须单表达式定型，无法按行给出不同结果类型。
    // 此处以 typeof() 断言**锁定当前可观察行为**并显式登记分歧，
    // 防止后续改动静默改变类型面。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE t_ty(x INTEGER)",
        "INSERT INTO t_ty VALUES (3)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let rewritten =
        spinduck_core::sql::rewrite_mod_zero("SELECT typeof(x % 1.5::DOUBLE PRECISION) FROM t_ty")
            .unwrap();
    let mut s = eng.ex.query(&rewritten, &BindMap::new()).unwrap();
    let got = s.fetch_many(1);
    assert_eq!(got.len(), 1);
    // DuckDB typeof() 返回类型名文本；DECIMAL(38,6) 为当前统一类型
    let ty = match &got[0][0] {
        SpinValue::Str(s) => s.clone(),
        other => panic!("typeof 应返回字符串，实得 {other:?}"),
    };
    assert!(
        ty.contains("DECIMAL") || ty.contains("DOUBLE"),
        "类型面漂移锁定：{ty}（openGauss 参照 integer）"
    );
}

#[test]
fn should_reject_extreme_exponent_divisor_like_gaussdb() {
    // 十六轮④：`1.0e-9223372036854775808` 超出 openGauss 数值字面量
    // 词法域（|指数|>1000 → 语法错误）——改写层 BIZ-0136 显式拒绝；
    // 旧实现 saturating 下溢按零值走零模返回被除数 1.0（错误行为，
    // 曾被"不 panic + Decimal(1.0)"断言固化成绿色）。
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_ex RETURN NUMBER IS \
         v NUMBER; BEGIN SELECT 1 % 1.0e-9223372036854775808 \
         INTO v FROM sys_dummy; RETURN v; END;";
    let error = eng.register(sql).unwrap_err();
    assert_eq!(error.code.0, "BIZ-0136", "{error}");
}
