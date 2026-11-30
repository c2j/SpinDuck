//! `%` 浮点族除数 int8 解析 / 运行期类型族分派守护（GaussDB A 模式实测）。
//!
//! 从 guard_pl_mod_reject.rs 拆出（AGENTS §3 规模限制）：覆盖
//! int%浮点族字面量 rint 解析、REAL/FLOAT4 精度、聚合族补证、
//! 非字面量除数运行期 typeof 分派、rint 溢出对称、引号聚合名、
//! 数组下标主元、TIME(p>6)、整数字面量聚合实参与结果类型锁定。
#![cfg(feature = "native")]

use spinduck_core::{BindMap, DuckExecutor, Engine, RuleRegistry, SpinValue};

fn engine() -> Engine {
    let eng = Engine::new(
        Box::new(DuckExecutor::open_in_memory().unwrap()),
        RuleRegistry::default(),
    );
    eng.ex
        .execute("CREATE TABLE sys_dummy(dummy VARCHAR)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("INSERT INTO sys_dummy VALUES ('X')", &BindMap::new())
        .unwrap();
    eng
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
    // acc 族可证 Int（`x::INTEGER` cast）→ int8 解析路径，结果类型
    // 为 INTEGER——与 openGauss `pg_typeof` 参照 `integer` 一致
    // （十七轮⑦：不再用 Decimal(1.0) 宽松值固化类型漂移）。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE t_fd(x INTEGER)",
        "INSERT INTO t_fd VALUES (3),(7)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let sql = "CREATE OR REPLACE FUNCTION f_col RETURN INTEGER IS \
         v INTEGER; BEGIN \
         SELECT x::INTEGER % 1.5::DOUBLE PRECISION INTO v FROM t_fd WHERE x = 3; \
         RETURN v; END;";
    eng.register(sql).unwrap();
    // x=3：int8 解析 rint(1.5)=2 → 3%2=1，INTEGER 族精确返回
    assert_eq!(
        eng.call("f_col", &[]).unwrap().return_value,
        Some(SpinValue::Int(1))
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
fn should_lock_result_typeof_int_family_operand_float_divisor() {
    // 十七轮⑦：值语义已对齐（int8 解析），类型面对**可证整数族**
    // 操作数精确锁定参照 `integer`——`x::INTEGER % 1.5::DP` 的
    // int8 路径产出 INTEGER%INTEGER，不再以 contains(DECIMAL||DOUBLE)
    // 固化已知分歧。
    // 已知残留分歧（登记不修）：裸列 `x % 1.5::DP` 的 acc 族不可证，
    // typeof 分派 CASE 两分支统一为 DOUBLE——单表达式无法按行给出
    // 不同结果类型，openGauss 参照 integer 此处仍漂移为 DOUBLE。
    let eng = engine();
    for sql in [
        "CREATE TABLE t_ty(x INTEGER)",
        "INSERT INTO t_ty VALUES (3)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let rewritten = spinduck_core::sql::rewrite_mod_zero(
        "SELECT typeof(x::INTEGER % 1.5::DOUBLE PRECISION) FROM t_ty",
    )
    .unwrap();
    let mut s = eng.ex.query(&rewritten, &BindMap::new()).unwrap();
    let got = s.fetch_many(1);
    assert_eq!(got.len(), 1);
    let ty = match &got[0][0] {
        SpinValue::Str(s) => s.clone(),
        other => panic!("typeof 应返回字符串，实得 {other:?}"),
    };
    assert_eq!(ty, "INTEGER", "类型面须锁定参照 integer：{ty}");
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

// ── 十七轮复审：运行期操作数族分派 / 引号聚合名 / rint 溢出对称 ──
// 参照值均来自 openGauss 5.0.0 A 模式实测（评审 6105867405）。

/// 注册 `SELECT <expr> INTO v FROM <from>` 例程并调用取值。
fn eval_from(eng: &mut Engine, expr: &str, from: &str) -> SpinValue {
    let sql = format!(
        "CREATE OR REPLACE FUNCTION f_probe RETURN NUMBER IS \
         v NUMBER; BEGIN SELECT {expr} INTO v FROM {from}; RETURN v; END;"
    );
    eng.register(&sql).unwrap();
    eng.call("f_probe", &[])
        .unwrap()
        .return_value
        .unwrap_or_else(|| panic!("f_probe({expr}) returned no value"))
}

#[test]
fn should_dispatch_nonliteral_dp_divisor_by_runtime_typeof() {
    // ① 阻断：非字面量 DP 除数——运行期 typeof 分派。
    // `x % y`（BIGINT列×DP列）/ `3 % -(1.5::DP)` / `3 % '1.5'::DP`
    // 参照均为 1（int8 解析 rint(±1.5)=±2 → 3%±2=1）。
    // acc 族 Unknown 或除数含 float cast 且非 NULL 字面量/mod() 调用
    // → 生成 CASE typeof 分派；CASE 两分支统一 DOUBLE，值正确、
    // 类型面登记为已知残留分歧（裸列 acc 不可证）。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE t_nd(x BIGINT, y DOUBLE PRECISION)",
        "INSERT INTO t_nd VALUES (3, 1.5)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let v = eval_from(&mut eng, "x % y", "t_nd");
    assert_eq!(v, SpinValue::Decimal(1_000_000, 38, 6));
    // 一元负号除数：括号内首词符号不构成字面量 → 运行期分派。
    let v = eval_select(&mut eng, "3 % -(1.5::DOUBLE PRECISION)");
    assert_eq!(v, SpinValue::Decimal(1_000_000, 38, 6));
    // 字符串 cast 除数：同上。
    let v = eval_select(&mut eng, "3 % '1.5'::DOUBLE PRECISION");
    assert_eq!(v, SpinValue::Decimal(1_000_000, 38, 6));
}

#[test]
fn should_keep_native_fmod_when_runtime_operands_are_float_family() {
    // 对照守护：两侧运行期均浮点族 → 分派 CASE 落 ELSE 原生 fmod，
    // `7.5 % 2.0 = 1.5` 数值语义不受影响。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE t_ff(a DOUBLE PRECISION, b DOUBLE PRECISION)",
        "INSERT INTO t_ff VALUES (7.5, 2.0)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    let v = eval_from(&mut eng, "a % b", "t_ff");
    assert_eq!(v, SpinValue::Decimal(1_500_000, 38, 6));
}

#[test]
fn should_treat_quoted_aggregate_name_as_count_family() {
    // ② 阻断：引号聚合名——`"count"(*)` 在 openGauss 是大小写敏感
    // 的聚合调用，等价 COUNT(*)（int8 族）。聚合被误判为普通列名时
    // 会被移入无 FROM 派生表（当前三行 1），修复后单行 3%0→被除数。
    // 注意：`"COUNT"`（大写引号）不是聚合名，参照侧亦按列名处理。
    // CTE+聚合整句不能走 eval_select（SELECT INTO 包装），直接 query。
    let eng = engine();
    let rewritten = spinduck_core::sql::rewrite_mod_zero(
        "WITH t(x) AS (VALUES (1),(2),(3)) \
         SELECT \"count\"(*) % 0 FROM t",
    )
    .unwrap();
    let mut s = eng.ex.query(&rewritten, &BindMap::new()).unwrap();
    let got = s.fetch_many(10);
    // 参照：单行 3——count(*)=3，3%0 按 openGauss 取被除数 3。
    assert_eq!(got.len(), 1, "聚合不得散成多行：{got:?}");
    assert_eq!(got[0][0], SpinValue::Int(3));
}

#[test]
fn should_reject_first_operand_rint_overflow_for_int_acc() {
    // ③ 阻断对称：`1e300::DP % 3` 参照 ERROR integer out of range。
    // 首操作数 rint 溢出 + 后续操作数 Int 族 → BIZ-0136（此前只对
    // 第二操作数溢出拒绝，首操作数溢出被静默 fmod 成 0）。
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_ovf RETURN NUMBER IS \
         v NUMBER; BEGIN \
         SELECT 1e300::DOUBLE PRECISION % 3 INTO v FROM sys_dummy; \
         RETURN v; END;";
    let error = eng.register(sql).unwrap_err();
    assert_eq!(error.code.0, "BIZ-0136", "{error}");
}

#[test]
fn should_keep_float_fmod_when_both_sides_float_family() {
    // ③ 阻断对称另一半：`1.5::DP % 1e300::DP` 参照 1.5——两侧均浮点族
    // 保留数值 fmod，不查 int8 范围（此前对除数 Overflow 无条件
    // BIZ-0136）。
    let v = eval_select(
        &mut engine(),
        "1.5::DOUBLE PRECISION % 1e300::DOUBLE PRECISION",
    );
    assert_eq!(v, SpinValue::Decimal(1_500_000, 38, 6));
}

#[test]
fn should_fold_array_subscript_primary_before_percent() {
    // ④ 高：数组下标主元——`(array[3,7])[1] % 0` 参照 3（被除数）。
    // primary_end 须消费 `)` 后的 `[index]` 后缀链，否则 % 不被改写。
    let v = eval_select(&mut engine(), "(ARRAY[3,7])[1] % 0");
    assert_eq!(v, SpinValue::Int(3));
}

#[test]
fn should_warn_truncate_time_precision_above_six() {
    // ⑤ 高：TIME(p>6) 按"警告截断到 6"处理不拒绝（参照 WARNING
    // `TIME(7) precision reduced to maximum allowed, 6`）。
    // `::TIME(7)` 须在改写层剥除参数（DuckDB binder 不收 TIME 参数），
    // 且 TIME 实参经 strptime→TIMESTAMP 供给 strftime。
    // 参照：`7 % to_char(TIME '12:00'::TIME(7),'HH24')::INTEGER` = 7%12 = 7。
    let v = eval_select(
        &mut engine(),
        "7 % to_char(TIME '12:00'::TIME(7), 'HH24')::INTEGER",
    );
    assert_eq!(v, SpinValue::Int(7));
}

#[test]
fn should_prove_int_family_for_integer_literal_aggregate_args() {
    // ⑥ 高：整数字面量聚合实参——`SUM(1)`/`MIN(1)`/`MAX(1)` 结果族可证
    // Int；单行 FROM 下 `agg(1) % 1.5::DP` 参照 1（int8 解析 1%2=1）。
    let mut eng = engine();
    for expr in [
        "SUM(1) % 1.5::DOUBLE PRECISION",
        "MIN(1) % 1.5::DOUBLE PRECISION",
        "MAX(1) % 1.5::DOUBLE PRECISION",
    ] {
        let v = eval_from(&mut eng, expr, "sys_dummy");
        assert_eq!(v, SpinValue::Int(1), "{expr}");
    }
}
